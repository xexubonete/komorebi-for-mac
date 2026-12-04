use crate::DISPLAY_INDEX_PREFERENCES;
use crate::LibraryError;
use crate::accessibility::AccessibilityApi;
use crate::accessibility::attribute_constants::kAXFocusedApplicationAttribute;
use crate::accessibility::attribute_constants::kAXFocusedWindowAttribute;
use crate::accessibility::attribute_constants::kAXFullScreenAttribute;
use crate::accessibility::attribute_constants::kAXPositionAttribute;
use crate::accessibility::attribute_constants::kAXSizeAttribute;
use crate::accessibility::error::AccessibilityApiError;
use crate::accessibility::error::AccessibilityError;
use crate::application::Application;
use crate::cf_array_as;
use crate::container::Container;
use crate::core::Rect;
use crate::core::rect_ext::RectExt;
use crate::core_graphics::CoreGraphicsApi;
use crate::ioreg::IoReg;
use crate::monitor::Monitor;
use crate::monitor::MonitorInfo;
use crate::window::RuleDebug;
use crate::window::Window;
use crate::window::WindowInfo;
use crate::window_manager::WindowManager;
use color_eyre::eyre;
use color_eyre::eyre::OptionExt;
use dispatch2::DispatchQueue;
use objc2::MainThreadMarker;
use objc2_app_kit::NSApplicationActivationPolicy;
use objc2_app_kit::NSDeviceDescriptionKey;
use objc2_app_kit::NSEvent;
use objc2_app_kit::NSScreen;
use objc2_app_kit::NSWorkspace;
use objc2_application_services::AXUIElement;
use objc2_application_services::AXValue;
use objc2_application_services::AXValueType;
use objc2_core_foundation::CFBoolean;
use objc2_core_foundation::CFDictionary;
use objc2_core_foundation::CFRetained;
use objc2_core_foundation::CFString;
use objc2_core_foundation::CGPoint;
use objc2_core_foundation::CGRect;
use objc2_core_foundation::CGSize;
use objc2_core_graphics::CGEvent;
use objc2_core_graphics::CGEventSource;
use objc2_core_graphics::CGEventSourceStateID;
use objc2_core_graphics::CGMainDisplayID;
use objc2_foundation::NSDictionary;
use objc2_foundation::NSNumber;
use objc2_foundation::NSString;
use objc2_foundation::NSURL;
use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::ffi::c_void;
use std::path::Path;
use std::ptr::NonNull;

pub struct MacosApi;

impl MacosApi {
    pub fn set_wallpaper(path: &Path, display_id: u32) -> eyre::Result<()> {
        let path_str = path
            .to_str()
            .ok_or_eyre("Invalid path encoding")?
            .to_string();

        DispatchQueue::main().exec_async(move || {
            let ns_path = NSString::from_str(&path_str);
            let url = NSURL::fileURLWithPath(&ns_path);

            let mtm = unsafe { MainThreadMarker::new_unchecked() };
            let screens = NSScreen::screens(mtm);

            for screen in &screens {
                if let Some(did) = screen
                    .deviceDescription()
                    .objectForKey(&NSDeviceDescriptionKey::from_str("NSScreenNumber"))
                    && let Ok(did) = did.downcast::<NSNumber>()
                    && did.as_u32() == display_id
                {
                    let workspace = NSWorkspace::sharedWorkspace();
                    unsafe {
                        if let Err(error) = workspace.setDesktopImageURL_forScreen_options_error(
                            &url,
                            &screen,
                            &NSDictionary::new(),
                        ) {
                            tracing::warn!("failed to set wallpaper: {error}")
                        }
                    }
                }
            }
        });

        Ok(())
    }
}

impl MacosApi {
    #[tracing::instrument(skip_all)]
    pub fn load_monitor_information(wm: &mut WindowManager) -> Result<(), LibraryError> {
        let all_devices = Self::latest_monitor_information()?;

        let monitors = &mut wm.monitors;
        let monitor_usr_idx_map = &mut wm.monitor_usr_idx_map;

        'read: for device in all_devices {
            for monitor in monitors.elements() {
                if device.serial_number_id.eq(&monitor.serial_number_id) {
                    continue 'read;
                }
            }

            let m = device.clone();

            let mut index_preference = None;
            let display_index_preferences = DISPLAY_INDEX_PREFERENCES.read();
            for (index, id) in &*display_index_preferences {
                if m.serial_number_id.eq(id) {
                    index_preference = Option::from(index);
                }
            }

            if let Some(preference) = index_preference {
                while *preference >= monitors.elements().len() {
                    monitors.elements_mut().push_back(Monitor::placeholder());
                }

                let current_serial_id = monitors
                    .elements_mut()
                    .get(*preference)
                    .map_or("", |m| &m.serial_number_id);
                if current_serial_id == "PLACEHOLDER" {
                    let _ = monitors.elements_mut().remove(*preference);
                    monitors.elements_mut().insert(*preference, m);
                } else {
                    monitors.elements_mut().insert(*preference, m);
                }
            } else {
                monitors.elements_mut().push_back(m);
            }
        }

        monitors
            .elements_mut()
            .retain(|m| m.serial_number_id.ne("PLACEHOLDER"));

        // Rebuild monitor index map
        *monitor_usr_idx_map = HashMap::new();
        let mut added_monitor_idxs = Vec::new();
        for (index, id) in &*DISPLAY_INDEX_PREFERENCES.read() {
            if let Some(m_idx) = monitors
                .elements()
                .iter()
                .position(|m| m.serial_number_id.eq(id))
            {
                monitor_usr_idx_map.insert(*index, m_idx);
                added_monitor_idxs.push(m_idx);
            }
        }

        let max_usr_idx = monitors
            .elements()
            .len()
            .max(monitor_usr_idx_map.keys().max().map_or(0, |v| *v));

        let mut available_usr_idxs = (0..max_usr_idx)
            .filter(|i| !monitor_usr_idx_map.contains_key(i))
            .collect::<Vec<_>>();

        let not_added_monitor_idxs = (0..monitors.elements().len())
            .filter(|i| !added_monitor_idxs.contains(i))
            .collect::<Vec<_>>();

        for i in not_added_monitor_idxs {
            if let Some(next_usr_idx) = available_usr_idxs.first() {
                monitor_usr_idx_map.insert(*next_usr_idx, i);
                available_usr_idxs.remove(0);
            } else if let Some(idx) = monitor_usr_idx_map.keys().max() {
                monitor_usr_idx_map.insert(*idx, i);
            }
        }

        Ok(())
    }

    /// Refresh the size and work area of every monitor from what macOS reports now, and
    /// say whether any monitor was found to refresh.
    ///
    /// Monitors are matched by serial number, the key the rest of the monitor
    /// reconciliation already uses, and the display id is refreshed from it. The id is
    /// macOS's handle for the connection, not the display; matching on it here was the one
    /// place that did not agree with the others about which monitor was which.
    ///
    /// Laying the windows out for the new size is left to the caller, which does it once
    /// for every monitor when the displays have settled. Doing it here, once per display
    /// reported, retiled the focused workspace in the middle of the change and gave up on
    /// the first window that did not answer -- which right after a wake is most of them.
    pub fn update_monitor_work_areas(wm: &mut WindowManager) -> eyre::Result<bool> {
        let all_devices = Self::latest_monitor_information()?;
        let mut updated = false;

        for device in all_devices {
            // Display ids change when a display is reconnected, the serial number does not
            for monitor in wm.monitors_mut() {
                if monitor.serial_number_id == device.serial_number_id {
                    monitor.id = device.id;
                    monitor.size = device.size;
                    monitor.work_area_size = device.work_area_size;
                    updated = true;

                    tracing::info!(
                        "updated monitor size and work area for monitor {}",
                        monitor.serial_number_id
                    );
                }
            }
        }

        Ok(updated)
    }

    pub fn latest_monitor_information() -> Result<Vec<Monitor>, LibraryError> {
        let screens = NSScreen::screens(MainThreadMarker::new().unwrap());
        let mut network_attached_screens = vec![];

        for display_id in CoreGraphicsApi::connected_display_ids()? {
            let serial_number = CoreGraphicsApi::display_serial_number(display_id);
            network_attached_screens.push((serial_number, display_id));
        }

        let monitor_info = IoReg::query_monitors()?;

        let mut monitor_info_map = HashMap::new();
        for m in monitor_info {
            monitor_info_map.insert(m.serial_number, m);
        }

        // total hackery for iPad second screen stuff over the network
        for info in monitor_info_map.values() {
            network_attached_screens
                .retain(|(serial_number, _)| serial_number != &info.serial_number);
        }

        for (serial_number, display_id) in network_attached_screens {
            for screen in &screens {
                if let Some(did) = screen
                    .deviceDescription()
                    .objectForKey(&NSDeviceDescriptionKey::from_str("NSScreenNumber"))
                    && let Ok(did) = did.downcast::<NSNumber>()
                    && did.as_u32() == display_id
                {
                    monitor_info_map.insert(
                        serial_number,
                        MonitorInfo {
                            alphanumeric_serial_number: serial_number.to_string(),
                            manufacturer_id: "".to_string(),
                            product_name: screen.localizedName().to_string(),
                            legacy_manufacturer_id: "".to_string(),
                            product_id: "".to_string(),
                            serial_number,
                            week_of_manufacture: "".to_string(),
                            year_of_manufacture: "".to_string(),
                        },
                    );
                }
            }
        }

        let mut all_devices = vec![];

        for display_id in CoreGraphicsApi::connected_display_ids()? {
            let serial_number = CoreGraphicsApi::display_serial_number(display_id);
            if let Some(info) = monitor_info_map.get(&serial_number) {
                for screen in &screens {
                    if let Some(did) = screen
                        .deviceDescription()
                        .objectForKey(&NSDeviceDescriptionKey::from_str("NSScreenNumber"))
                    {
                        let display_bounds = CoreGraphicsApi::display_bounds(display_id);
                        if let Ok(did) = did.downcast::<NSNumber>()
                            && did.as_u32() == display_id
                        {
                            let size = Rect::from(display_bounds);

                            let visible_frame = screen.visibleFrame();
                            let primary_display_height =
                                CoreGraphicsApi::display_bounds(CGMainDisplayID())
                                    .size
                                    .height;

                            let quartz_visible_frame = CGRect::new(
                                CGPoint::new(
                                    visible_frame.origin.x,
                                    primary_display_height
                                        - visible_frame.origin.y
                                        - visible_frame.size.height,
                                ),
                                CGSize::new(visible_frame.size.width, visible_frame.size.height),
                            );

                            let work_area_size = Rect::from(quartz_visible_frame);

                            let monitor = Monitor::new(
                                display_id,
                                size,
                                work_area_size,
                                &info.product_name,
                                &info.alphanumeric_serial_number,
                            );

                            all_devices.push(monitor);
                        }
                    }
                }
            }
        }

        Ok(all_devices)
    }

    #[tracing::instrument(skip_all)]
    /// Take every running application's windows out of macOS full screen, before
    /// anything else about startup is decided.
    ///
    /// CGWindowListCopyWindowInfo -- the enumeration the rest of startup is built on --
    /// asks for windows "on screen", and a full-screen window lives on a Space of its
    /// own that is not the one active when komorebi starts. It is not filtered out: it is
    /// never reported. So a window left full screen when the session ended (a video
    /// playing, the lid closed) never reaches the loop below at all, however careful the
    /// checks in it are -- its cell in the grid stays empty and the window is nowhere to
    /// be found. Reported and fixed as [`crate::window::Window::is_native_fullscreen`]
    /// first; that fix could not fire because it lived downstream of a list that had
    /// already dropped the window.
    ///
    /// This runs first and reaches every window a different way: the Accessibility API,
    /// asked application by application through the system's own list of running
    /// processes, which does not care what Space a window is on. Exiting full screen is
    /// itself asynchronous, so a short wait follows before the CGWindowList-based
    /// enumeration below, giving macOS time to finish moving the window back onto a
    /// normal Space where that enumeration can see it.
    fn rescue_fullscreen_windows() {
        // TIMING: this asks every running application for its windows over Accessibility,
        // which is a round trip per process. Grep marker: TIMING fullscreen-rescue.
        let started = std::time::Instant::now();
        let workspace = NSWorkspace::sharedWorkspace();
        let mut rescued_any = false;
        let mut asked = 0usize;

        for running in workspace.runningApplications().iter() {
            // Only applications that appear in the Dock. The rest are helpers, agents and
            // extensions -- 101 processes were being asked, and about ninety of them have
            // no windows to speak of. Each question is a round trip to another process
            // over Accessibility, and the whole pass cost 3.6 seconds of a startup the
            // user is waiting through.
            //
            // A window cannot be in macOS full screen without belonging to an application
            // that can be brought to the front, so nothing that matters here is skipped.
            if running.activationPolicy() != NSApplicationActivationPolicy::Regular {
                continue;
            }

            let pid = running.processIdentifier();

            // Every other application, including komorebi's own, either has no windows
            // to speak of or is not one Accessibility will hand a window list for without
            // first being granted the entitlement it does not have. A failure here is the
            // ordinary case, not a problem.
            let Ok(application) = Application::new(pid) else {
                continue;
            };

            asked += 1;

            let Some(elements) = application.window_elements() else {
                continue;
            };

            for element in elements {
                let Ok(window) = Window::new(element, application.clone()) else {
                    continue;
                };

                if !window.is_native_fullscreen() {
                    continue;
                }

                tracing::warn!(
                    "STARTUP window {} ({:?}) found in full screen via Accessibility                      (CGWindowList would not have reported it); taking it out",
                    window.id,
                    window.exe()
                );

                if let Err(error) = window.leave_native_fullscreen() {
                    tracing::warn!(
                        "could not take window {} out of full screen: {error}",
                        window.id
                    );
                    continue;
                }

                rescued_any = true;
            }
        }

        tracing::warn!(
            "TIMING fullscreen-rescue took={}ms ({asked} applications asked)",
            started.elapsed().as_millis()
        );

        if rescued_any {
            // Leaving full screen is animated and asynchronous; CGWindowListCopyWindowInfo
            // called immediately after can still miss the window mid-transition. A second
            // or so is comfortably more than the animation takes and is paid only on the
            // rare startup that actually had something to rescue.
            std::thread::sleep(std::time::Duration::from_millis(1200));
        }
    }

    pub fn load_workspace_information(wm: &mut WindowManager) -> Result<(), LibraryError> {
        Self::rescue_fullscreen_windows();

        let mut monitor_size_map = HashMap::new();
        let mut monitor_focused_ws = HashMap::new();
        // Keyed by the monitor the window sits on; None for a window outside every
        // monitor, which is only kept if the session below claims it.
        let mut monitor_window_map: HashMap<Option<usize>, Vec<Window>> = HashMap::new();
        let mut valid_window_count = 0;

        for (idx, monitor) in wm.monitors.elements().iter().enumerate() {
            monitor_size_map.insert(idx, monitor.size);
            monitor_focused_ws.insert(idx, monitor.focused_workspace_idx());
        }

        if let Some(window_list_info) = CoreGraphicsApi::window_list_info() {
            tracing::info!("{} windows found", window_list_info.len());

            for raw_window_info in cf_array_as::<CFDictionary>(&window_list_info) {
                let raw = WindowInfo::new(raw_window_info);
                let raw_owner = raw.owner_name_for_trace();
                let raw_bounds = raw.bounds_for_trace();

                if let Some(info) = raw.validated() {
                    let window_rect = Rect::from(info.bounds);
                    let mut monitors_hit: Vec<Option<usize>> = monitor_size_map
                        .iter()
                        .filter(|(_, size)| size.contains(&window_rect))
                        .map(|(idx, _)| Some(*idx))
                        .collect();

                    // A window outside every monitor is usually one komorebi itself parked
                    // off-screen (x = -width) to hide a workspace that was not showing. After
                    // a crash or an unclean stop nothing brings it back, and skipping it here
                    // left it lost and unmanaged: Rider on Oct 5, then Ghostty, Brave,
                    // WhatsApp and Preview on Nov 3. So it goes through like the others and
                    // the session decides below: if it remembers the window, it is adopted
                    // into its workspace, and the layout (or hiding) places it again.
                    if monitors_hit.is_empty() {
                        monitors_hit.push(None);
                    }

                    for monitor_idx in &monitors_hit {
                        let application = match wm.applications.entry(info.owner_pid) {
                            Entry::Occupied(entry) => entry.into_mut(),
                            Entry::Vacant(vacant) => {
                                let mut application = Application::new(info.owner_pid)?;
                                // TODO: this ain't great, fix this OBS workaround
                                application.observe(&wm.run_loop, None);
                                vacant.insert(application)
                            }
                        };

                        match application.window_by_id(info.window_id) {
                            Some(window) => {
                                let mut rule_debug = RuleDebug::default();
                                if window.should_manage(None, &mut rule_debug)? {
                                    // Off-screen ones are observed only once adopted.
                                    if monitor_idx.is_some() {
                                        window.observe(&wm.run_loop, None)?;
                                    }
                                    monitor_window_map
                                        .entry(*monitor_idx)
                                        .or_default()
                                        .push(window);
                                    valid_window_count += 1
                                } else {
                                    tracing::warn!(
                                        "SKIP {raw_owner:?} id={} should_manage said no",
                                        info.window_id
                                    );
                                }
                            }
                            None => tracing::warn!(
                                "SKIP {raw_owner:?} id={} accessibility does not know it",
                                info.window_id
                            ),
                        }
                    }
                } else {
                    // At debug: these are dozens of tiny system windows -- menu bar
                    // icons, mostly -- and they say nothing useful.
                    tracing::debug!(
                        "SKIP {raw_owner:?} does not pass the initial filter {raw_bounds:?}"
                    );
                }
            }

            tracing::info!("{valid_window_count} valid windows identified");
        }

        // Restore the window→workspace map from the previous session.
        // - rset (apps still alive): match by window id (exact).
        // - logout/login (same boot, apps reopened with new ids): match by
        //   app+title (best-effort).
        // - Mac reboot: load() returns None (different boot uuid), so each
        //   window goes to its geometry monitor's focused workspace.
        let mut session = crate::session::load();
        let was_focused = session.as_ref().map(crate::session::SessionState::focused);

        // TRACE: whether the previous layout was found at all, and how big it was. If the
        // windows come back piled into one workspace, this says whether there was nothing
        // to restore from or whether there was and it did not match. Grep marker: STARTUP.
        match &session {
            Some(state) => tracing::warn!(
                "STARTUP session found with {} windows, ids_are_current={}",
                state.windows.len(),
                state.ids_are_current
            ),
            None => tracing::warn!("STARTUP no session to restore from"),
        }

        // Off-screen windows last, so a title match never takes a session entry away
        // from a window that is actually on a screen.
        let mut monitor_window_map: Vec<_> = monitor_window_map.into_iter().collect();
        monitor_window_map.sort_by_key(|(geom, _)| geom.is_none());

        for (geom_monitor_idx, windows) in monitor_window_map {
            let fallback_ws = geom_monitor_idx
                .and_then(|idx| monitor_focused_ws.get(&idx))
                .copied()
                .unwrap_or(0);

            for window in windows {
                let exe = window.exe().unwrap_or_default();
                let title = window.title().unwrap_or_default();

                // usize::MAX as the remembered slot means "no opinion": the window was
                // not in the session, so it goes on the end like it always did.
                let selected = session.as_ref().is_some_and(|s| {
                    s.windows.iter().any(|w| {
                        w.selected
                            && ((s.ids_are_current && w.window_id == window.id && w.exe == exe)
                                || (!title.is_empty() && w.exe == exe && w.title == title))
                    })
                });

                let remembered = session
                    .as_mut()
                    .and_then(|s| s.take_match(window.id, &exe, &title))
                    .filter(|(m, _, _)| wm.monitors.elements().get(*m).is_some());

                let (target_monitor, target_ws, target_slot) = match (remembered, geom_monitor_idx)
                {
                    (Some(target), _) => target,
                    (None, Some(geom)) => (geom, fallback_ws, usize::MAX),
                    // Outside every monitor and not in the session: it may be legitimately
                    // somewhere else, so it is left alone as before.
                    (None, None) => {
                        tracing::warn!(
                            "SKIP {exe:?} id={} outside every monitor and not in the session",
                            window.id
                        );
                        continue;
                    }
                };

                if geom_monitor_idx.is_none() {
                    tracing::warn!(
                        "STARTUP adopting off-screen window {} ({exe:?}) from the session",
                        window.id
                    );
                    window.observe(&wm.run_loop, None)?;
                }

                // One line per window. At debug: the summary above is what catches a
                // session that failed to restore, and that one stays visible.
                tracing::debug!(
                    "STARTUP window {} ({exe:?}, {title:?}) -> monitor {target_monitor} workspace {target_ws} slot {target_slot} {}",
                    window.id,
                    if target_slot == usize::MAX {
                        "(NOT in session)"
                    } else {
                        "(from session)"
                    }
                );

                let mut container = Container::default();
                container.windows_mut().push_back(window);

                if let Some(monitor) = wm.monitors.elements_mut().get_mut(target_monitor) {
                    // The session may reference a workspace index that doesn't exist yet
                    // because postload() creates workspaces AFTER init() runs. Create the
                    // workspace on demand so the session can place the window correctly;
                    // postload() will apply its config over it later (ensure_workspace_count
                    // is idempotent).
                    monitor.ensure_workspace_count(target_ws + 1);
                    if let Some(workspace) = monitor.workspaces_mut().get_mut(target_ws) {
                        // Into the slot it came from, so the grid is dealt out the way it
                        // was left rather than in whatever order macOS enumerated the
                        // windows -- which is by depth, and so follows what was looked at
                        // most recently.
                        //
                        // Windows arrive in no particular order, so a remembered slot can
                        // be past the end of what has been placed so far; it settles as
                        // the rest arrive, and anything still out of range lands last.
                        let containers = workspace.containers_mut();

                        let landed = if target_slot <= containers.len() {
                            containers.insert(target_slot, container);
                            target_slot
                        } else {
                            containers.push_back(container);
                            containers.len() - 1
                        };

                        // The container the user had selected in this workspace, so
                        // coming back lands on the window they left rather than on
                        // whichever one happens to be first.
                        if selected {
                            workspace.containers.focus(landed);
                        }
                    }
                }
            }
        }

        // Back to the workspace the user was on. Recovering from a screensaver or a
        // sleep otherwise lands on the first workspace, which is rarely where they were
        // -- and since komorebi is restarted for them rather than by them, it looks like
        // the desk moved on its own.
        if let Some((monitor_idx, workspace_idx)) = was_focused
            && let Some(monitor) = wm.monitors.elements_mut().get_mut(monitor_idx)
            && monitor.workspaces().get(workspace_idx).is_some()
        {
            monitor.workspaces.focus(workspace_idx);
            wm.monitors.focus(monitor_idx);
        }

        // Keep unmatched session entries for late-arriving windows. After
        // logout/login, apps reopen asynchronously — most arrive as Show events
        // in process_event AFTER init completes. pending_session lets
        // process_event place those windows in their remembered workspace
        // instead of the focused one.
        if let Some(s) = session
            && !s.windows.is_empty()
        {
            tracing::info!(
                "{} session entries pending (apps not yet started)",
                s.windows.len()
            );
            wm.pending_session = Some(s);
        }

        Ok(())
    }

    pub fn center_cursor_in_rect(rect: &Rect) -> Result<(), LibraryError> {
        Ok(CoreGraphicsApi::warp_mouse_cursor_position(
            rect.left + (rect.right / 2),
            rect.top + (rect.bottom / 2),
        )?)
    }

    // #[track_caller] // use this to with std::panic::Location::caller() to debug failures
    #[tracing::instrument(skip_all)]
    pub fn window_rect(element: &AXUIElement) -> Result<CGRect, AccessibilityError> {
        let mut position_receiver = std::ptr::null();
        let mut size_receiver = std::ptr::null();

        unsafe {
            match AccessibilityApiError::from(element.copy_attribute_value(
                &CFString::from_static_str(kAXPositionAttribute),
                NonNull::from_mut(&mut position_receiver),
            )) {
                AccessibilityApiError::Success => {}
                error => {
                    tracing::error!("failed to get window position: {error}");
                    return Err(error.into());
                }
            };

            match AccessibilityApiError::from(element.copy_attribute_value(
                &CFString::from_static_str(kAXSizeAttribute),
                NonNull::from_mut(&mut size_receiver),
            )) {
                AccessibilityApiError::Success => {}
                error => {
                    tracing::error!("failed to get window size: {error}");
                    return Err(error.into());
                }
            };

            let mut rect = CGRect::default();

            AXValue::value(
                &*position_receiver.cast::<AXValue>(),
                AXValueType::CGPoint,
                NonNull::from_mut(&mut rect.origin).cast::<c_void>(),
            );
            AXValue::value(
                &*size_receiver.cast::<AXValue>(),
                AXValueType::CGSize,
                NonNull::from_mut(&mut rect.size).cast::<c_void>(),
            );

            Ok(rect)
        }
    }

    pub fn foreground_window_id() -> Option<u32> {
        unsafe {
            let syswide = AXUIElement::new_system_wide();
            let app = AccessibilityApi::copy_attribute_value::<AXUIElement>(
                &syswide,
                kAXFocusedApplicationAttribute,
            )?;

            let window = AccessibilityApi::copy_attribute_value::<AXUIElement>(
                &app,
                kAXFocusedWindowAttribute,
            )?;

            AccessibilityApi::window_id(&window).ok()
        }
    }

    pub fn foreground_window() -> Option<CFRetained<AXUIElement>> {
        unsafe {
            let syswide = AXUIElement::new_system_wide();
            let app = AccessibilityApi::copy_attribute_value::<AXUIElement>(
                &syswide,
                kAXFocusedApplicationAttribute,
            )?;

            AccessibilityApi::copy_attribute_value::<AXUIElement>(&app, kAXFocusedWindowAttribute)
        }
    }

    /// Whether this window is in the macOS full-screen mode.
    ///
    /// Not the same as a window filling the screen: full screen moves the window onto a
    /// Space of its own, where komorebi has no say over it at all.
    pub fn is_native_fullscreen(element: &AXUIElement) -> bool {
        AccessibilityApi::copy_attribute_value::<CFBoolean>(element, kAXFullScreenAttribute)
            .is_some_and(|value| value.as_bool())
    }

    /// Whether the window that has keyboard focus is in the macOS full-screen mode --
    /// that is, whether the user is looking at a full-screen Space right now.
    ///
    /// Three Accessibility round trips (application, window, attribute), so it belongs on
    /// the paths that are about to move focus or the desktop, not on every event.
    pub fn foreground_is_native_fullscreen() -> bool {
        Self::foreground_window().is_some_and(|window| Self::is_native_fullscreen(&window))
    }

    /// The process id of the application that is in front right now, as the accessibility API
    /// says, or `None` if it will not say
    pub fn frontmost_process_id() -> Option<i32> {
        unsafe {
            let syswide = AXUIElement::new_system_wide();
            let app = AccessibilityApi::copy_attribute_value::<AXUIElement>(
                &syswide,
                kAXFocusedApplicationAttribute,
            )?;

            let mut pid = 0;
            app.pid(NonNull::from_mut(&mut pid));

            (pid != 0).then_some(pid)
        }
    }

    pub fn cursor_pos() -> CGPoint {
        let source = CGEventSource::new(CGEventSourceStateID::HIDSystemState);
        let event = CGEvent::new(source.as_deref());
        CGEvent::location(event.as_deref())
    }

    pub fn monitor_from_point(point: CGPoint) -> Option<u32> {
        CoreGraphicsApi::display_with_point(point)
    }

    pub fn left_mouse_button_is_pressed() -> bool {
        NSEvent::pressedMouseButtons() & 0x1 != 0
    }

    pub fn activate_finder() {
        use objc2_app_kit::NSApplicationActivationOptions;

        DispatchQueue::main().exec_sync(move || {
            let workspace = NSWorkspace::sharedWorkspace();

            let apps = workspace.runningApplications();
            for app in apps.iter() {
                if let Some(bundle_id) = app.bundleIdentifier()
                    && bundle_id.to_string() == "com.apple.finder"
                {
                    // Activate without opening a new window
                    app.activateWithOptions(NSApplicationActivationOptions::empty());
                    return;
                }
            }

            tracing::warn!("could not find running Finder application");
        });
    }
}
