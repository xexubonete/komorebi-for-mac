use crate::accessibility::AccessibilityApi;
use crate::macos_api::MacosApi;
use crate::reaper;
use crate::reaper::ReaperNotification;
use crate::window_manager_event::ManualNotification;
use crate::window_manager_event::SystemNotification;
use crate::window_manager_event::WindowManagerEvent;
use crate::window_manager_event_listener;
use crossbeam_channel::Receiver;
use crossbeam_channel::Sender;
use objc2_core_foundation::CFMachPort;
use objc2_core_foundation::CFRetained;
use objc2_core_foundation::CFRunLoop;
use objc2_core_foundation::kCFRunLoopDefaultMode;
use objc2_core_graphics::CGEvent;
use objc2_core_graphics::CGEventTapLocation;
use objc2_core_graphics::CGEventTapOptions;
use objc2_core_graphics::CGEventTapPlacement;
use objc2_core_graphics::CGEventTapProxy;
use objc2_core_graphics::CGEventType;
use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::LazyLock;
use std::sync::atomic::AtomicPtr;
use std::sync::atomic::Ordering;

pub struct InputEventListener {
    port: CFRetained<CFMachPort>,
}

/// The tap, for the callback to turn back on when macOS turns it off.
static TAP: AtomicPtr<CFMachPort> = AtomicPtr::new(std::ptr::null_mut());

/// Left mouse releases waiting for [`handle_mouse_up`].
///
/// Everything the tap does has to be instant. While the callback runs, macOS holds back
/// every keystroke and click in the system, not only the ones the tap asked for: a slow
/// callback is a frozen keyboard and mouse. Looking at the window in front used to happen
/// right in the callback, and that is a round trip to the application in front -- busy or
/// hung, it would have frozen the whole machine for as long as Accessibility waits on it,
/// seconds per click. This came up chasing a keyboard freeze (2026-12-04, monocle on a
/// Brave Incognito window). That freeze turned out to be Brave holding secure keyboard
/// input, which hides every keystroke from skhd, but this was the one way komorebi could
/// have done the same. So the tap only says the button went up, and a thread of its own
/// does the looking.
///
/// One slot: the thread asks what is in front when it gets there, so a release queued
/// behind another says nothing the first will not find out.
static MOUSE_UPS: LazyLock<(Sender<()>, Receiver<()>)> =
    LazyLock::new(|| crossbeam_channel::bounded(1));

extern "C-unwind" fn callback(
    _: CGEventTapProxy,
    event_type: CGEventType,
    mut event_ref: NonNull<CGEvent>,
    _listener: *mut c_void,
) -> *mut CGEvent {
    // macOS turns the tap off when the callback is too slow to answer, and leaves it off:
    // from then on no click or key release reaches the reaper, and nothing says so
    if event_type == CGEventType::TapDisabledByTimeout
        || event_type == CGEventType::TapDisabledByUserInput
    {
        if let Some(tap) = unsafe { TAP.load(Ordering::Acquire).as_ref() } {
            tracing::warn!("input event tap was turned off, turning it back on");
            CGEvent::tap_enable(tap, true);
        }

        return unsafe { event_ref.as_mut() };
    }

    // this should cover both clicking the close button and closing out something
    // by using cmd+w or cmd+q since some apps don't send events on close
    reaper::send_notification(ReaperNotification::MouseUpKeyUp);

    if event_type == CGEventType::LeftMouseUp {
        // Full means a release is already waiting, which covers this one too
        let _ = MOUSE_UPS.0.try_send(());
    }

    unsafe { event_ref.as_mut() }
}

fn listen_for_mouse_ups() {
    std::thread::spawn(|| {
        while MOUSE_UPS.1.recv().is_ok() {
            handle_mouse_up();
        }
    });
}

fn handle_mouse_up() {
    // this one is only really for when people "drag" a tab out of one window
    // to create another window - we wanna make sure it gets handled because
    // events don't get sent sometimes
    let Some(element) = MacosApi::foreground_window() else {
        return;
    };

    let mut pid = 0;
    unsafe {
        element.pid(NonNull::from_mut(&mut pid));
    }

    if pid == 0 {
        return;
    }

    let window_id = AccessibilityApi::window_id(&element).ok();

    // Send MoveEnd to handle pending drag-to-swap operations
    // macOS doesn't reliably fire AXWindowMoved after mouse release
    if let Some(event) = WindowManagerEvent::from_system_notification(
        SystemNotification::Manual(ManualNotification::MoveEnd),
        pid,
        window_id,
    ) {
        window_manager_event_listener::send_notification(event);
    }

    // Send ResizeEnd to handle pending resize operations
    // macOS doesn't reliably fire AXWindowResized after mouse release
    if let Some(event) = WindowManagerEvent::from_system_notification(
        SystemNotification::Manual(ManualNotification::ResizeEnd),
        pid,
        window_id,
    ) {
        window_manager_event_listener::send_notification(event);
    }

    // Handle tab dragging to create new windows
    if let Some(event) = WindowManagerEvent::from_system_notification(
        SystemNotification::Manual(ManualNotification::ShowOnInputEvent),
        pid,
        window_id,
    ) {
        window_manager_event_listener::send_notification(event);
    }
}

impl InputEventListener {
    pub fn init(run_loop: &CFRunLoop) -> Option<Self> {
        let mouse_event_mask = (1 << CGEventType::LeftMouseUp.0) | (1 << CGEventType::KeyUp.0);
        let mut port = None;

        unsafe {
            let tap_port = CGEvent::tap_create(
                CGEventTapLocation::HIDEventTap,
                CGEventTapPlacement::HeadInsertEventTap,
                CGEventTapOptions::Default,
                mouse_event_mask,
                Some(callback),
                std::ptr::null_mut(),
            );

            if let Some(tap_port) = &tap_port {
                port = Some(tap_port.clone());
                TAP.store(
                    std::ptr::from_ref::<CFMachPort>(tap_port).cast_mut(),
                    Ordering::Release,
                );
                listen_for_mouse_ups();
            }

            match CFMachPort::new_run_loop_source(None, tap_port.as_deref(), 0) {
                None => {}
                Some(source) => {
                    CFRunLoop::add_source(run_loop, Some(&source), kCFRunLoopDefaultMode);
                }
            }
        }

        port.map(|port| Self { port })
    }
}

impl Drop for InputEventListener {
    fn drop(&mut self) {
        TAP.store(std::ptr::null_mut(), Ordering::Release);
        CFMachPort::invalidate(&self.port);
        CGEvent::tap_enable(&self.port, false);
    }
}
