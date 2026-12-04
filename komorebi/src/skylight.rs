// Private SkyLight/CoreGraphics APIs
//
// Read operations (CGS*) are used for querying window server state.
// Write operations (SLS*) are used for animation screen update batching.
//
// What is only nice to have is not linked but looked up when it is first wanted (see
// `FrontProcess::resolve`), so that a symbol that goes away does not stop komorebi from starting.
use std::ffi::CStr;
use std::ffi::c_char;
use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::LazyLock;
use std::sync::atomic::AtomicU32;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

unsafe extern "C" {
    // Read operations - these APIs are undocumented but stable - their usage should not disrupt the window manager.
    pub fn CGSMainConnectionID() -> i32;
    pub fn CGSGetActiveSpace(cid: i32) -> u64;

    // Write operations for animation - these APIs are undocumented and I don't know how stable they are
    // SLSDisableUpdate freezes screen compositing - all window changes are batched
    pub fn SLSDisableUpdate(cid: i32) -> i32;
    // SLSReenableUpdate resumes compositing - all batched changes appear at once
    pub fn SLSReenableUpdate(cid: i32) -> i32;

    // Compositor-level window move — bypasses Accessibility API IPC,
    // operates directly on the window server for sub-frame latency.
    // point is (x, y) in CG screen coordinates (origin top-left).
    pub fn SLSMoveWindow(cid: i32, wid: u32, point: *const objc2_core_foundation::CGPoint) -> i32;
}

use parking_lot::Mutex;

/// How many live scopes are asking for the screen to hold still.
static FROZEN_DEPTH: Mutex<usize> = Mutex::new(0);

/// Hold the screen still until this is dropped.
///
/// The window server composites every window move as it happens, so a workspace change --
/// several windows coming back from off-screen, several more being parked there -- is
/// drawn as a sequence of separate frames. What that looks like is windows arriving one
/// at a time and the previous workspace leaving piece by piece.
///
/// Freezing compositing batches the whole thing into a single frame. This already existed
/// around the layout pass, which is why the incoming windows arrive together; the stages
/// either side of it -- focusing, and hiding the workspace being left -- were outside it
/// and still drew themselves one window at a time.
///
/// Nesting is safe and is the point: an outer scope covering a whole workspace change
/// makes the inner one around the layout a no-op, so the screen thaws once, at the end.
///
/// If komorebi were to die holding this, macOS re-enables compositing by itself after
/// about a second. The screen cannot stay frozen.
pub struct ScreenHeldStill {
    connection_id: i32,
}

pub fn hold_screen_still() -> ScreenHeldStill {
    let connection_id = unsafe { CGSMainConnectionID() };
    let mut depth = FROZEN_DEPTH.lock();

    if *depth == 0 {
        unsafe { SLSDisableUpdate(connection_id) };
    }

    *depth += 1;

    ScreenHeldStill { connection_id }
}

impl Drop for ScreenHeldStill {
    fn drop(&mut self) {
        let mut depth = FROZEN_DEPTH.lock();
        *depth = depth.saturating_sub(1);

        if *depth == 0 {
            unsafe { SLSReenableUpdate(self.connection_id) };
        }
    }
}

unsafe extern "C" {
    // `RTLD_DEFAULT` is what is asked for here: everything the process has loaded
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
}

const RTLD_DEFAULT: *mut c_void = -2isize as *mut c_void;

/// Asks for a request to be treated as one that the user made: one from a process that is not in
/// the front is otherwise compared with the last input of the user, and turned away as expired if
/// there has been any since the request was stamped, which for komorebi is when it started.
const USER_GENERATED: u32 = 0x200;

/// How many requests in a row the window server may refuse before nothing is asked of it again
const MAX_CONSECUTIVE_FAILURES: u32 = 3;

/// How long an application that was asked to come to the front is given to get there before the
/// window server is asked directly.
///
/// Activating one lands about 30ms after `activateWithOptions` returns (window server log,
/// 2026-12-04: the process is made the front one after komorebi has finished focusing), and an
/// application that is busy takes longer. Asking the window server while the activation is still
/// on its way costs the window its keyboard focus (see `follow_up_activation`), so this errs long:
/// it only delays the case where the activation was turned away.
const ACTIVATION_GRACE: Duration = Duration::from_millis(200);

/// Every activation komorebi asks for, counted, so that a follow-up can tell it has been
/// superseded by a later one
static ACTIVATIONS: AtomicU64 = AtomicU64::new(0);

/// A process, as the window server knows it. What is in it is only for the window server.
#[repr(C)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ProcessSerialNumber {
    high: u32,
    low: u32,
}

type GetProcessForPid = unsafe extern "C" fn(pid: i32, psn: *mut ProcessSerialNumber) -> i32;
type GetFrontProcess = unsafe extern "C" fn(psn: *mut ProcessSerialNumber) -> i32;
type SetFrontProcessWithOptions =
    unsafe extern "C" fn(psn: *const ProcessSerialNumber, window_id: u32, options: u32) -> i32;

struct FrontProcessApi {
    get_process_for_pid: GetProcessForPid,
    get_front_process: GetFrontProcess,
    set_front_process_with_options: SetFrontProcessWithOptions,
}

struct FrontProcess {
    api: Option<FrontProcessApi>,
    failures: AtomicU32,
}

fn lookup(name: &CStr) -> Option<NonNull<c_void>> {
    NonNull::new(unsafe { dlsym(RTLD_DEFAULT, name.as_ptr()) })
}

impl FrontProcess {
    fn resolve() -> Self {
        let get_process_for_pid = lookup(c"GetProcessForPID");
        let get_front_process = lookup(c"_SLPSGetFrontProcess");
        let set_front_process_with_options = lookup(c"_SLPSSetFrontProcessWithOptions");

        let api = match (
            get_process_for_pid,
            get_front_process,
            set_front_process_with_options,
        ) {
            (
                Some(get_process_for_pid),
                Some(get_front_process),
                Some(set_front_process_with_options),
            ) => unsafe {
                Some(FrontProcessApi {
                    get_process_for_pid: std::mem::transmute::<*mut c_void, GetProcessForPid>(
                        get_process_for_pid.as_ptr(),
                    ),
                    get_front_process: std::mem::transmute::<*mut c_void, GetFrontProcess>(
                        get_front_process.as_ptr(),
                    ),
                    set_front_process_with_options: std::mem::transmute::<
                        *mut c_void,
                        SetFrontProcessWithOptions,
                    >(
                        set_front_process_with_options.as_ptr()
                    ),
                })
            },
            _ => {
                tracing::warn!(
                    "the window server's way of bringing an application to the front was not found, activating applications the usual way only"
                );
                None
            }
        };

        Self {
            api,
            failures: AtomicU32::new(0),
        }
    }

    /// The process the window server has in front, which is the one that gets the keyboard
    fn front(&self) -> Option<ProcessSerialNumber> {
        let api = self.api.as_ref()?;

        let mut psn = ProcessSerialNumber::default();
        let status = unsafe { (api.get_front_process)(&mut psn) };
        (status == 0).then_some(psn)
    }

    fn serial_number(&self, process_id: i32) -> Option<ProcessSerialNumber> {
        let api = self.api.as_ref()?;

        let mut psn = ProcessSerialNumber::default();
        let status = unsafe { (api.get_process_for_pid)(process_id, &mut psn) };
        if status != 0 {
            tracing::debug!("no process serial number for process {process_id}: {status}");
            return None;
        }

        Some(psn)
    }

    fn request(&self, process_id: i32, window_id: u32) -> bool {
        let Some(api) = &self.api else {
            return false;
        };

        if self.failures.load(Ordering::Relaxed) >= MAX_CONSECUTIVE_FAILURES {
            return false;
        }

        // a process that is on its way out has no serial number, which is for the usual way to
        // make of what it will, and is nothing to hold against the window server
        let Some(psn) = self.serial_number(process_id) else {
            return false;
        };

        let status =
            unsafe { (api.set_front_process_with_options)(&psn, window_id, USER_GENERATED) };

        // A yes is not taken for it: the request is answered once the window server has done
        // what it is going to do, so a process that is not in front straight after was not put
        // there, whatever it said.
        if status == 0 && self.front() == Some(psn) {
            self.failures.store(0, Ordering::Relaxed);
            return true;
        }

        let refusal: &dyn std::fmt::Display = if status == 0 {
            &"it said yes and left another process in front"
        } else {
            &status
        };

        let failures = self.failures.fetch_add(1, Ordering::Relaxed) + 1;
        if failures >= MAX_CONSECUTIVE_FAILURES {
            tracing::warn!(
                "the window server refused to bring process {process_id} to the front: {refusal}, and {failures} times in a row, so it is not asked again"
            );
        } else {
            tracing::warn!(
                "the window server refused to bring process {process_id} to the front: {refusal}"
            );
        }

        false
    }
}

static FRONT_PROCESS: LazyLock<FrontProcess> = LazyLock::new(FrontProcess::resolve);

/// The process in front at the window server right now, to hand to `follow_up_activation` once
/// an application has been asked to come to the front.
pub fn front_process() -> Option<ProcessSerialNumber> {
    // there is no window server to ask when testing
    if cfg!(test) {
        return None;
    }

    FRONT_PROCESS.front()
}

/// An activation that is waited on, to see whether it lands.
struct Activation {
    process_id: i32,
    window_id: u32,
    front_before: ProcessSerialNumber,
    asked_at: Instant,
    generation: u64,
}

/// Ask the window server to bring the application of a window to the front if activating it, which
/// has just been asked for, does not get it there.
///
/// Activating an application from here, which is not the one in front, is a request that is
/// stamped with the time komorebi started, and on some machines the window server turns it away as
/// expired once the user has typed or clicked anything since: the application that was in front
/// stays there, and focus only moves in komorebi. Asking the window server directly, as a request
/// of the user's, does get the process to the front, but not the window: the application keeps
/// its keyboard focus on the window it used last, while the border moves to the one komorebi
/// focused. That is the way it went after upstream made it the first thing asked (95ec707,
/// merged on 2026-12-04): the keys stopped following the border, although every request brought
/// the right process to the front (window server log). Hammerspoon measured the same with
/// Chrome, whose last used window kept the keyboard 7 times out of 7 (Hammerspoon2 #490).
///
/// So the window server is only asked when the activation has not landed by `ACTIVATION_GRACE`,
/// and only if nothing has happened since: komorebi has not activated anything else, and the
/// process in front is still `front_before`. Anything else in front means something has come
/// forward since, which is not for this to undo.
///
/// It is a private API that is looked up the first time it is wanted, and what it says is only
/// believed for as long as it keeps saying yes, and the process it was asked for is in front
/// afterwards. After three refusals in a row it is not asked again.
pub fn follow_up_activation(
    process_id: i32,
    window_id: u32,
    front_before: Option<ProcessSerialNumber>,
) {
    // every activation supersedes the ones before it, whether it needs following up or not
    let generation = ACTIVATIONS.fetch_add(1, Ordering::Relaxed) + 1;

    // there is no window server to ask when testing
    if cfg!(test) {
        return;
    }

    let Some(front_before) = front_before else {
        return;
    };

    // an application that was in front already has nowhere to come to
    if FRONT_PROCESS.serial_number(process_id) == Some(front_before) {
        return;
    }

    let activation = Activation {
        process_id,
        window_id,
        front_before,
        asked_at: Instant::now(),
        generation,
    };

    if FOLLOW_UPS.try_send(activation).is_err() {
        tracing::warn!("could not follow up the activation of process {process_id}");
    }
}

static FOLLOW_UPS: LazyLock<crossbeam_channel::Sender<Activation>> =
    LazyLock::new(follow_up_activations);

fn follow_up_activations() -> crossbeam_channel::Sender<Activation> {
    let (sender, receiver) = crossbeam_channel::bounded::<Activation>(50);

    std::thread::spawn(move || {
        // The user is waiting on the keyboard here, but only when an activation was turned away,
        // and then a few milliseconds more make no difference.
        crate::qos::set_for_current_thread(crate::qos::QosClass::UserInitiated);

        for activation in receiver {
            std::thread::sleep(
                (activation.asked_at + ACTIVATION_GRACE).saturating_duration_since(Instant::now()),
            );

            if ACTIVATIONS.load(Ordering::Relaxed) != activation.generation {
                continue;
            }

            if FRONT_PROCESS.front() != Some(activation.front_before) {
                continue;
            }

            // Grep marker: FOCUS activation.
            tracing::warn!(
                "FOCUS activation of process {} did not land within {}ms, asking the window server for window {}",
                activation.process_id,
                ACTIVATION_GRACE.as_millis(),
                activation.window_id
            );

            FRONT_PROCESS.request(activation.process_id, activation.window_id);
        }
    });

    sender
}

#[cfg(test)]
mod tests {
    use super::*;

    extern "C" fn serial_number_found(pid: i32, psn: *mut ProcessSerialNumber) -> i32 {
        unsafe { (*psn).low = pid as u32 };
        0
    }

    extern "C" fn no_serial_number(_pid: i32, _psn: *mut ProcessSerialNumber) -> i32 {
        -600
    }

    // what the window server has in front, as a fake of it would say
    extern "C" fn front_is<const PROCESS_ID: u32>(psn: *mut ProcessSerialNumber) -> i32 {
        unsafe { (*psn).low = PROCESS_ID };
        0
    }

    fn front_process(
        get_process_for_pid: GetProcessForPid,
        get_front_process: GetFrontProcess,
        set_front_process_with_options: SetFrontProcessWithOptions,
    ) -> FrontProcess {
        FrontProcess {
            api: Some(FrontProcessApi {
                get_process_for_pid,
                get_front_process,
                set_front_process_with_options,
            }),
            failures: AtomicU32::new(0),
        }
    }

    #[test]
    fn a_symbol_that_is_not_there_is_not_found() {
        assert!(lookup(c"komorebi_is_not_a_symbol_of_any_library").is_none());
    }

    // Not run with the others, because it is for finding out whether an update of macOS has taken
    // the symbols away, which komorebi is meant to carry on through: `cargo test -- --ignored`
    #[test]
    #[ignore = "needs the real symbols, to find out whether they are still there"]
    fn the_symbols_are_there() {
        let front_process = FrontProcess::resolve();
        assert!(front_process.api.is_some());

        // and the first of them is for this process, which it knows
        let api = front_process.api.unwrap();
        let mut psn = ProcessSerialNumber::default();
        let status = unsafe { (api.get_process_for_pid)(std::process::id() as i32, &mut psn) };
        assert_eq!(status, 0);
        assert!(psn.low != 0);
    }

    #[test]
    fn without_the_symbols_nothing_is_asked_and_nothing_goes_wrong() {
        let front_process = FrontProcess {
            api: None,
            failures: AtomicU32::new(0),
        };

        assert!(!front_process.request(1, 2));
    }

    #[test]
    fn nothing_is_asked_of_the_window_server_when_testing() {
        assert!(super::front_process().is_none());

        // and nothing is waited on either
        follow_up_activation(1, 2, Some(ProcessSerialNumber::default()));
    }

    #[test]
    fn a_request_that_is_accepted_is_made_for_the_user_and_for_the_window() {
        static CALLS: AtomicU32 = AtomicU32::new(0);

        extern "C" fn accepts(
            psn: *const ProcessSerialNumber,
            window_id: u32,
            options: u32,
        ) -> i32 {
            assert_eq!(unsafe { (*psn).low }, 79469);
            assert_eq!(window_id, 27576);
            assert_eq!(options, USER_GENERATED);
            CALLS.fetch_add(1, Ordering::Relaxed);
            0
        }

        let front_process = front_process(serial_number_found, front_is::<79469>, accepts);

        assert!(front_process.request(79469, 27576));
        assert_eq!(CALLS.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn a_process_without_a_serial_number_is_left_to_the_usual_way_and_is_not_held_against_it() {
        static CALLS: AtomicU32 = AtomicU32::new(0);

        extern "C" fn counts(_: *const ProcessSerialNumber, _: u32, _: u32) -> i32 {
            CALLS.fetch_add(1, Ordering::Relaxed);
            0
        }

        let front_process = front_process(no_serial_number, front_is::<1>, counts);

        for _ in 0..MAX_CONSECUTIVE_FAILURES * 2 {
            assert!(!front_process.request(1, 2));
        }

        assert_eq!(CALLS.load(Ordering::Relaxed), 0);
        assert_eq!(front_process.failures.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn a_window_server_that_keeps_refusing_is_not_asked_again() {
        static CALLS: AtomicU32 = AtomicU32::new(0);

        extern "C" fn refuses(_: *const ProcessSerialNumber, _: u32, _: u32) -> i32 {
            CALLS.fetch_add(1, Ordering::Relaxed);
            1000
        }

        let front_process = front_process(serial_number_found, front_is::<1>, refuses);

        for _ in 0..MAX_CONSECUTIVE_FAILURES {
            assert!(!front_process.request(1, 2));
        }
        assert_eq!(CALLS.load(Ordering::Relaxed), MAX_CONSECUTIVE_FAILURES);

        for _ in 0..10 {
            assert!(!front_process.request(1, 2));
        }
        assert_eq!(CALLS.load(Ordering::Relaxed), MAX_CONSECUTIVE_FAILURES);
    }

    #[test]
    fn a_refusal_now_and_then_does_not_turn_it_off() {
        static CALLS: AtomicU32 = AtomicU32::new(0);

        // refuses every other request
        extern "C" fn refuses_every_other(_: *const ProcessSerialNumber, _: u32, _: u32) -> i32 {
            if CALLS.fetch_add(1, Ordering::Relaxed).is_multiple_of(2) {
                1000
            } else {
                0
            }
        }

        let front_process = front_process(serial_number_found, front_is::<1>, refuses_every_other);

        for round in 0..20 {
            assert_eq!(front_process.request(1, 2), round % 2 == 1);
        }

        assert_eq!(CALLS.load(Ordering::Relaxed), 20);
    }

    #[test]
    fn a_yes_that_leaves_another_process_in_front_is_a_refusal() {
        static CALLS: AtomicU32 = AtomicU32::new(0);

        extern "C" fn says_yes(_: *const ProcessSerialNumber, _: u32, _: u32) -> i32 {
            CALLS.fetch_add(1, Ordering::Relaxed);
            0
        }

        // process 1 is asked for, and process 2 stays in front
        let front_process = front_process(serial_number_found, front_is::<2>, says_yes);

        for _ in 0..MAX_CONSECUTIVE_FAILURES {
            assert!(!front_process.request(1, 2));
        }
        assert_eq!(CALLS.load(Ordering::Relaxed), MAX_CONSECUTIVE_FAILURES);

        for _ in 0..10 {
            assert!(!front_process.request(1, 2));
        }
        assert_eq!(CALLS.load(Ordering::Relaxed), MAX_CONSECUTIVE_FAILURES);
    }

    #[test]
    fn an_application_in_front_is_told_from_the_others_by_its_serial_number() {
        extern "C" fn says_yes(_: *const ProcessSerialNumber, _: u32, _: u32) -> i32 {
            0
        }

        let front_process = front_process(serial_number_found, front_is::<79469>, says_yes);

        // what `follow_up_activation` asks to tell an application already in front
        assert_eq!(front_process.front(), front_process.serial_number(79469));
        assert_ne!(front_process.front(), front_process.serial_number(1));
    }
}
