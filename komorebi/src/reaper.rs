use crate::TABBED_APPLICATIONS;
use crate::accessibility::error::AccessibilityError;
use crate::border_manager;
use crate::window::Window;
use crate::window_manager::WindowManager;
use crossbeam_channel::Receiver;
use crossbeam_channel::Sender;
use parking_lot::Mutex;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

pub enum ReaperNotification {
    InvalidWindow(u32),
    MouseUpKeyUp,
}

static CHANNEL: OnceLock<(Sender<ReaperNotification>, Receiver<ReaperNotification>)> =
    OnceLock::new();

pub fn channel() -> &'static (Sender<ReaperNotification>, Receiver<ReaperNotification>) {
    CHANNEL.get_or_init(|| crossbeam_channel::bounded(50))
}

fn event_tx() -> Sender<ReaperNotification> {
    channel().0.clone()
}

fn event_rx() -> Receiver<ReaperNotification> {
    channel().1.clone()
}

pub fn send_notification(notification: ReaperNotification) {
    if event_tx().try_send(notification).is_err() {
        tracing::warn!("channel is full; dropping notification")
    }
}

pub fn listen_for_notifications(wm: Arc<Mutex<WindowManager>>) {
    std::thread::spawn(move || {
        loop {
            match handle_notifications(wm.clone()) {
                Ok(()) => {
                    tracing::warn!("restarting finished thread");
                }
                Err(error) => {
                    tracing::warn!("restarting failed thread: {}", error);
                }
            }
        }
    });
}

fn handle_notifications(wm: Arc<Mutex<WindowManager>>) -> color_eyre::Result<()> {
    tracing::info!("listening");

    let receiver = event_rx();

    'notification: for notification in receiver {
        let mut wm = wm.lock();
        if wm.is_paused {
            tracing::debug!("skipping reaper notification while wm is paused");
            continue 'notification;
        }

        handle_notification(&mut wm, notification, Window::is_valid)?;
    }

    Ok(())
}

pub(crate) fn handle_notification(
    wm: &mut WindowManager,
    notification: ReaperNotification,
    is_valid: impl Fn(&Window) -> bool,
) -> color_eyre::Result<()> {
    // Nothing is reaped while the screen is covered: see [`SCREEN_COVERED`]. That goes for
    // the mouse-up and key-up check too, which asks every window whether it is still there
    // and would hear "no" from all of them -- typing the password at the lock screen is a
    // string of key-ups.
    if screen_is_covered() {
        if let ReaperNotification::InvalidWindow(window_id) = notification {
            tracing::warn!(
                "not reaping {window_id} while the screen is covered; it is still there"
            );
        }

        return Ok(());
    }

    match notification {
        ReaperNotification::InvalidWindow(window_id) => reap_window(wm, window_id)?,
        ReaperNotification::MouseUpKeyUp => {
            // This must not move any window: it is handled as soon as the button goes up, ahead
            // of the events queued for the end of a drag, and a window put back on its tile
            // would be measured against where it was dragged from, which is backwards
            let invalid = invalid_window_ids(wm, is_valid)?;
            if invalid.is_empty() {
                return Ok(());
            }

            // A window closed with a click or a key press can be reaped here before its
            // Destroy event is handled: this thread hears of the click as it happens, asking
            // the application about the window waits until it has finished closing it, and
            // the Destroy event then waits for this thread to let go of the window manager.
            // Whatever the Destroy arm does once a window here has closed therefore has to
            // happen here too, or the focus macOS hands to another workspace is followed
            // there. See `WindowManager::hand_focus_back_after_closing`.
            let windows_before = wm
                .focused_workspace()
                .map(|workspace| workspace.containers().len())
                .unwrap_or(0);

            // Where the selection was. Reaping empties containers in place and laying out
            // prunes them without moving the selection, which can leave it on a neighbour --
            // the window that would then be focused. The Destroy arm removes the window
            // instead, which steps back to the container before it; this does the same.
            let (selected_window, selected_idx) = wm
                .focused_workspace()
                .map(|workspace| {
                    (
                        workspace
                            .focused_container()
                            .and_then(|container| container.focused_window())
                            .map(|window| window.id),
                        workspace.focused_container_idx(),
                    )
                })
                .unwrap_or((None, 0));

            for window_id in invalid {
                reap_window(wm, window_id)?;
            }

            if let Ok(workspace) = wm.focused_workspace_mut() {
                match selected_window {
                    Some(window_id) if workspace.contains_window(window_id) => {
                        workspace.focus_container_by_window(window_id)?;
                    }
                    _ => workspace.focus_container(selected_idx.saturating_sub(1)),
                }
            }

            wm.hand_focus_back_after_closing(windows_before)?;
        }
    }

    Ok(())
}

/// The windows of the focused workspace that no longer exist
fn invalid_window_ids(
    wm: &WindowManager,
    is_valid: impl Fn(&Window) -> bool,
) -> color_eyre::Result<Vec<u32>> {
    let workspace = wm.focused_workspace()?;

    let windows = workspace
        .containers()
        .iter()
        .chain(workspace.monocle_container.iter())
        .flat_map(|container| container.windows().iter())
        .chain(workspace.floating_windows().iter());

    Ok(windows
        .filter(|window| !is_valid(window))
        .map(|window| window.id)
        .collect())
}

fn reap_window(wm: &mut WindowManager, window_id: u32) -> color_eyre::Result<()> {
    let mut should_update = false;
    for monitor in wm.monitors_mut() {
        for workspace in monitor.workspaces_mut() {
            for container in workspace.containers_mut() {
                container.windows_mut().retain(|w| {
                    if w.id == window_id {
                        should_update = true;
                        tracing::info!("reaping window: {window_id}");
                    }

                    w.id != window_id
                });
            }

            if let Some(container) = &mut workspace.monocle_container {
                container.windows_mut().retain(|w| {
                    if w.id == window_id {
                        should_update = true;
                        tracing::info!("reaping window: {window_id}");
                    }

                    w.id != window_id
                });

                if container.windows().is_empty() {
                    workspace.monocle_container = None;
                    workspace.monocle_container_restore_idx = None;
                }
            }

            workspace.floating_windows_mut().retain(|w| {
                if w.id == window_id {
                    should_update = true;
                    tracing::info!("reaping window: {window_id}");
                }

                w.id != window_id
            });
        }
    }

    // If an invalid window was cleaned up, we update the workspace
    if should_update {
        wm.update_focused_workspace(false, false)?;
        border_manager::send_notification(None, Some(window_id), true);
    }

    Ok(())
}

/// Whether the screen is covered: a screensaver is up, or the machine has locked or
/// slept.
///
/// While it is, Accessibility cannot reach windows, and every call about them fails the
/// same way a call about a destroyed window does. That is not evidence of anything --
/// the windows are exactly where they were, behind whatever is covering them.
///
/// Reaping on that evidence emptied the model completely: measured, komorebi went from
/// six windows to **zero** when a screensaver came up for a few seconds. The recovery
/// then made it worse, because the wake-up script saw a model with nothing in it,
/// decided komorebi had lost its grip and restarted it onto an older saved session --
/// throwing away the layout that was, in fact, still perfectly fine on screen.
static SCREEN_COVERED: AtomicBool = AtomicBool::new(false);

pub fn note_screen_covered() {
    tracing::warn!("COVERED: windows are out of reach, nothing will be reaped");
    SCREEN_COVERED.store(true, Ordering::SeqCst);
}

pub fn note_screen_returned() {
    if SCREEN_COVERED.swap(false, Ordering::SeqCst) {
        tracing::warn!("COVERED lifted: windows are reachable again");
    }
}

pub fn screen_is_covered() -> bool {
    SCREEN_COVERED.load(Ordering::SeqCst)
}

pub fn notify_on_error(
    window: &Window,
    result: Result<(), AccessibilityError>,
) -> Result<(), AccessibilityError> {
    if let Err(_error) = &result {
        // Nothing is reaped while the screen is covered: see [`SCREEN_COVERED`].
        if screen_is_covered() {
            return result;
        }

        let mut should_reap = true;
        let tabbed_applications = TABBED_APPLICATIONS.lock();
        if tabbed_applications.contains(&window.application.name().unwrap_or_default())
            && window.is_valid()
        {
            should_reap = false;
        }

        if window.is_native_fullscreen() {
            tracing::debug!(
                "skipping reap for fullscreen window {} during position update failure",
                window.id
            );
            should_reap = false;
        }

        // calibre does some weird stuff when pressing on the menu options which cause
        // layout updates to fail, I guess we should also do a generic is_valid check here
        if window.is_valid() {
            should_reap = false;
        }

        if should_reap {
            send_notification(ReaperNotification::InvalidWindow(window.id));
        }
    }

    result
}
