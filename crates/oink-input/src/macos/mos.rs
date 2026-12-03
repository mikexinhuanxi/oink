//! Mos 4.2.1 compatibility at the existing Session capture boundary.
//!
//! Mos reverses/smooths at AnnotatedSession and posts smooth frames directly to
//! the target PID. Moving our tap behind it would lose consumed mouse wheels.
//! Mirror its direction policy on the forwarded copy instead. Local physical
//! wheels still reach Mos unchanged and retain its native smoothing pipeline.
//!
//! Mark received wheels for safe delivery at Session. At AnnotatedSession,
//! Quartz supplies the target PID, so an eligible Windows wheel can lose its
//! bypass marker and continue into the live Mos filter. Mos owns every smooth
//! frame. A missed handoff leaves the original event marked for pass-through.
//!
//! [Mos 4.2.1 scroll filter]: https://github.com/Caldis/Mos/blob/0ff06a4e787abd5d8568e31865481e75abe550b4/Mos/ScrollCore/ScrollCore.swift#L51-L67

use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, RwLock};
use std::time::Duration;

use objc2_app_kit::{NSRunningApplication, NSWorkspace};
use objc2_core_foundation::{
    CFBoolean, CFData, CFNumber, CFPreferencesAppSynchronize, CFPreferencesCopyAppValue, CFRetained, CFString,
};
use objc2_core_graphics::{
    CGError, CGEvent, CGEventField, CGEventFlags, CGEventSource, CGEventSourceStateID, CGEventTapInformation,
    CGEventTapLocation, CGEventTapOptions, CGEventType, CGGetEventTapList,
};
use objc2_foundation::NSString;
use oink_foundation::input::{CapturedEvent, InputEvent, ScrollPhase, SourceKind};
use serde::Deserialize;

const SMOOTH_MARKER: i64 = 0x4D4F53534D4F4F54;
const MAX_PENDING_WHEELS: usize = 64;
const WHEEL_HANDOFF_NS: u64 = 250_000_000;

// The injector posts the ordinary Oink wheel with its ordinary source. The
// timestamp is only used here to recognize the Windows wheel at Session.
static SUBMITTED_WHEELS: Mutex<VecDeque<u64>> = Mutex::new(VecDeque::new());
static SUBMITTED: AtomicUsize = AtomicUsize::new(0);
static SESSION: AtomicUsize = AtomicUsize::new(0);
static ANNOTATED: AtomicUsize = AtomicUsize::new(0);
static OFFERED: AtomicUsize = AtomicUsize::new(0);
static INVALID_TARGETS: AtomicUsize = AtomicUsize::new(0);

// Both taps are on the capture run loop. Between them, the event carries
// the ordinary Mos bypass marker as its fallback.
thread_local! {
    static PENDING_WHEELS: RefCell<VecDeque<u64>> = const { RefCell::new(VecDeque::new()) };
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Axes {
    x: bool,
    y: bool,
}

#[derive(Debug, Default)]
struct Snapshot {
    running: bool,
    fallback: Axes,
    by_pid: HashMap<i32, Axes>,
}

struct PollState {
    snapshot: Option<Snapshot>,
    refresh_pending: bool,
}

static POLL: RwLock<PollState> = RwLock::new(PollState {
    snapshot: None,
    refresh_pending: false,
});

pub(super) fn set_enabled(enabled: bool) {
    let mut state = POLL.write().unwrap_or_else(|e| e.into_inner());
    if enabled {
        state.snapshot.get_or_insert_with(Snapshot::default);
        if !state.refresh_pending {
            // Always queue this, even when called on the main thread.
            state.refresh_pending = super::main_queue::run_after(Duration::ZERO, refresh);
        }
    } else {
        state.snapshot = None;
    }
}

fn refresh() {
    {
        let mut state = POLL.write().unwrap_or_else(|e| e.into_inner());
        if state.snapshot.is_none() {
            state.refresh_pending = false;
            return;
        }
    }
    // App enumeration and preferences IO stay on the main queue, outside the lock.
    let next = objc2::rc::autoreleasepool(|_| read_snapshot());
    let active = next.running;
    let fallback = next.fallback;
    let changed = {
        let mut state = POLL.write().unwrap_or_else(|e| e.into_inner());
        let Some(current) = state.snapshot.as_mut() else {
            state.refresh_pending = false;
            return;
        };
        let changed = current.running != active || current.fallback != fallback;
        *current = next;
        state.refresh_pending = super::main_queue::run_after(Duration::from_millis(500), refresh);
        changed
    };
    if changed {
        tracing::info!(
            active,
            reverse_horizontal = fallback.x,
            reverse_vertical = fallback.y,
            "Mos scroll compatibility updated"
        );
    }
    let submitted = SUBMITTED.swap(0, Ordering::Relaxed);
    let session = SESSION.swap(0, Ordering::Relaxed);
    let annotated = ANNOTATED.swap(0, Ordering::Relaxed);
    let offered = OFFERED.swap(0, Ordering::Relaxed);
    let invalid_targets = INVALID_TARGETS.swap(0, Ordering::Relaxed);
    if submitted | session | annotated | offered | invalid_targets != 0 {
        tracing::info!(
            submitted,
            session,
            annotated,
            offered,
            invalid_targets,
            "remote wheel handoff"
        );
    }
}

fn read_snapshot() -> Snapshot {
    let apps = NSRunningApplication::runningApplicationsWithBundleIdentifier(&NSString::from_str("com.caldis.Mos"));
    let pids: Vec<_> = (0..apps.count())
        .map(|i| apps.objectAtIndex(i))
        .filter(|app| !app.isTerminated())
        .map(|app| app.processIdentifier())
        .collect();
    if pids.is_empty() || !active_mos_tap(&pids) {
        return Snapshot::default();
    }
    let domain = CFString::from_str("com.caldis.Mos");
    CFPreferencesAppSynchronize(&domain);
    let get = |key: &str| CFPreferencesCopyAppValue(&CFString::from_str(key), &domain);
    let boolean = |key: &str, default| {
        get(key)
            .and_then(|v| {
                v.downcast_ref::<CFBoolean>()
                    .map(|b| b.as_bool())
                    .or_else(|| v.downcast_ref::<CFNumber>().and_then(|n| n.as_i64()).map(|n| n != 0))
            })
            .unwrap_or(default)
    };
    let reverse = boolean("reverse", false);
    let global = Axes {
        x: reverse && boolean("reverseHorizontal", true),
        y: reverse && boolean("reverseVertical", true),
    };
    let allowlist = boolean("allowlist", false);
    let rules: Vec<AppRule> = get("applications")
        .and_then(|v| {
            let data = v.downcast_ref::<CFData>()?;
            // Mos stores a JSON array as CFData. Ignore corrupt/future formats;
            // source-local events are never rewritten by this integration.
            (data.len() <= 1024 * 1024)
                .then(|| serde_json::from_slice(&data.to_vec()).ok())
                .flatten()
        })
        .unwrap_or_default();
    let mut next = Snapshot {
        running: true,
        fallback: if allowlist { Axes::default() } else { global },
        by_pid: HashMap::new(),
    };
    if !rules.is_empty() {
        let running = NSWorkspace::sharedWorkspace().runningApplications();
        for i in 0..running.count() {
            let app = running.objectAtIndex(i);
            let bundle = app.bundleURL().and_then(|url| url.path()).map(|p| p.to_string());
            let executable = app.executableURL().and_then(|url| url.path()).map(|p| p.to_string());
            // Mos resolves bundle paths before executable paths.
            let rule = rules
                .iter()
                .find(|r| Some(r.path.as_str()) == bundle.as_deref())
                .or_else(|| rules.iter().find(|r| Some(r.path.as_str()) == executable.as_deref()));
            if let Some(rule) = rule {
                next.by_pid.insert(app.processIdentifier(), rule.axes(global));
            }
        }
    }
    next
}

fn active_mos_tap(pids: &[i32]) -> bool {
    let empty = CGEventTapInformation {
        eventTapID: 0,
        tapPoint: CGEventTapLocation::AnnotatedSessionEventTap,
        options: CGEventTapOptions::Default,
        eventsOfInterest: 0,
        tappingProcess: 0,
        processBeingTapped: 0,
        enabled: false,
        minUsecLatency: 0.,
        avgUsecLatency: 0.,
        maxUsecLatency: 0.,
    };
    let mut taps = vec![empty; 256];
    let mut count = 0;
    // SAFETY: both output pointers reference initialized writable storage; the
    // list capacity equals max_number_of_taps. A failed query disables adoption.
    let result = unsafe { CGGetEventTapList(taps.len() as u32, taps.as_mut_ptr(), &mut count) };
    result == CGError::Success && taps.iter().take(count as usize).any(|tap| mos_tap(tap, pids))
}

fn mos_tap(tap: &CGEventTapInformation, pids: &[i32]) -> bool {
    tap.enabled
        && tap.options == CGEventTapOptions::Default
        && tap.tapPoint == CGEventTapLocation::AnnotatedSessionEventTap
        && tap.eventsOfInterest & (1 << CGEventType::ScrollWheel.0) != 0
        && pids.contains(&tap.tappingProcess)
}

fn yes() -> bool {
    true
}

#[derive(Debug, Deserialize)]
struct AppRule {
    path: String,
    #[serde(default = "yes")]
    inherit: bool,
    #[serde(default)]
    scroll: ScrollRule,
}

#[derive(Debug, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct ScrollRule {
    reverse: bool,
    reverse_horizontal: bool,
    reverse_vertical: bool,
}
impl Default for ScrollRule {
    fn default() -> Self {
        Self {
            reverse: true,
            reverse_horizontal: true,
            reverse_vertical: true,
        }
    }
}
impl AppRule {
    fn axes(&self, global: Axes) -> Axes {
        if self.inherit {
            return global;
        }
        Axes {
            x: global.x && self.scroll.reverse && self.scroll.reverse_horizontal,
            y: global.y && self.scroll.reverse && self.scroll.reverse_vertical,
        }
    }
}

fn eligible_for_compensation(event: &CapturedEvent, remote: bool) -> bool {
    remote
        && event.source == SourceKind::Mouse
        && matches!(
            event.event,
            InputEvent::Scroll {
                phase: ScrollPhase::None,
                ..
            }
        )
}

pub(super) fn forwarded_scroll<'a>(event: &'a CapturedEvent, remote: bool, native: &CGEvent) -> Cow<'a, CapturedEvent> {
    if !eligible_for_compensation(event, remote) {
        return Cow::Borrowed(event);
    }
    let pid = CGEvent::integer_value_field(Some(native), CGEventField::EventTargetUnixProcessID) as i32;
    apply_direction(event, axes_for_pid(pid).unwrap_or_default())
}

fn axes_for_pid(pid: i32) -> Option<Axes> {
    let poll = POLL.read().unwrap_or_else(|e| e.into_inner());
    let state = poll.snapshot.as_ref().filter(|state| state.running)?;
    Some(state.by_pid.get(&pid).copied().unwrap_or(state.fallback))
}

fn apply_direction(event: &CapturedEvent, axes: Axes) -> Cow<'_, CapturedEvent> {
    if axes == Axes::default() {
        return Cow::Borrowed(event);
    }
    let mut forwarded = event.clone();
    if let InputEvent::Scroll {
        dx, dy, wheel_steps, ..
    } = &mut forwarded.event
    {
        let x = if axes.x { -1. } else { 1. };
        let y = if axes.y { -1. } else { 1. };
        *dx *= x;
        *dy *= y;
        if let Some(steps) = wheel_steps {
            steps.x *= x;
            steps.y *= y;
        }
    }
    Cow::Owned(forwarded)
}

fn active() -> bool {
    POLL.read()
        .unwrap_or_else(|e| e.into_inner())
        .snapshot
        .as_ref()
        .is_some_and(|state| state.running)
}

pub(super) fn prepare_received_scroll(event: &CGEvent, ty: CGEventType) {
    if ty == CGEventType::ScrollWheel {
        prepare_scroll(event, active());
    }
}

fn push_wheel(queue: &mut VecDeque<u64>, stamp: u64) {
    if queue.len() == MAX_PENDING_WHEELS {
        queue.pop_front();
    }
    queue.push_back(stamp);
}

fn take_wheel(queue: &mut VecDeque<u64>, stamp: u64, now: u64) -> bool {
    queue.retain(|candidate| now.saturating_sub(*candidate) <= WHEEL_HANDOFF_NS);
    queue
        .iter()
        .position(|&candidate| candidate == stamp)
        .and_then(|index| queue.remove(index))
        .is_some()
}

pub(super) fn submitted_wheel(stamp: u64) {
    push_wheel(&mut SUBMITTED_WHEELS.lock().unwrap_or_else(|e| e.into_inner()), stamp);
    SUBMITTED.fetch_add(1, Ordering::Relaxed);
}

fn prepare_scroll(event: &CGEvent, active: bool) {
    if !mark_received_scroll(event, active) {
        return;
    }
    let stamp = CGEvent::timestamp(Some(event));
    if take_wheel(
        &mut SUBMITTED_WHEELS.lock().unwrap_or_else(|e| e.into_inner()),
        stamp,
        super::tap::now_event_ns(),
    ) {
        SESSION.fetch_add(1, Ordering::Relaxed);
        PENDING_WHEELS.with(|queue| push_wheel(&mut queue.borrow_mut(), stamp));
    }
}

pub(super) fn clear_pending_wheels() {
    PENDING_WHEELS.with(|queue| queue.borrow_mut().clear());
}

pub(super) fn offer_received_scroll(event: &CGEvent) -> Option<CFRetained<CGEvent>> {
    offer_wheel(event, super::tap::now_event_ns(), axes_for_pid)
}

fn offer_wheel(
    event: &CGEvent,
    now: u64,
    target_axes: impl FnOnce(i32) -> Option<Axes>,
) -> Option<CFRetained<CGEvent>> {
    let field = |key| CGEvent::integer_value_field(Some(event), key);
    if field(CGEventField::EventSourceUserData) != SMOOTH_MARKER || !own_scroll(event, SMOOTH_MARKER) {
        return None;
    }
    let stamp = CGEvent::timestamp(Some(event));
    if !PENDING_WHEELS.with(|queue| take_wheel(&mut queue.borrow_mut(), stamp, now)) {
        return None;
    }
    ANNOTATED.fetch_add(1, Ordering::Relaxed);
    let flags = CGEvent::flags(Some(event));
    let shortcut = CGEventFlags::MaskControl.0 | CGEventFlags::MaskCommand.0 | CGEventFlags::MaskAlternate.0;
    if flags.0 & shortcut != 0
        || field(CGEventField::ScrollWheelEventScrollPhase) != 0
        || field(CGEventField::ScrollWheelEventMomentumPhase) != 0
        || field(CGEventField::ScrollWheelEventScrollCount) != 0
    {
        return None;
    }
    let pid = libc::pid_t::try_from(field(CGEventField::EventTargetUnixProcessID)).unwrap_or_default();
    // SAFETY: Signal 0 only checks that the Quartz-selected target still exists.
    if pid <= 1 || pid == std::process::id() as libc::pid_t || unsafe { libc::kill(pid, 0) } != 0 {
        INVALID_TARGETS.fetch_add(1, Ordering::Relaxed);
        return None;
    }
    let axes = target_axes(pid)?;
    // Use the same handoff as the native scroll trial: a detached copy with a
    // clean HID source. Keep the annotated target, location, and scroll data.
    // Until the copy is ready, the original remains a bypass event.
    let copy = CGEvent::new_copy(Some(event))?;
    let source = CGEventSource::new(CGEventSourceStateID::HIDSystemState)?;
    CGEventSource::set_local_events_suppression_interval(Some(&source), 0.0);
    CGEvent::set_source(Some(&copy), Some(&source));
    if CGEvent::integer_value_field(Some(&copy), CGEventField::EventSourceUserData) == SMOOTH_MARKER
        || CGEvent::integer_value_field(Some(&copy), CGEventField::EventTargetUnixProcessID) != i64::from(pid)
    {
        return None;
    }
    // The router has already resolved the Windows wheel direction. Counter
    // Mos's target-app reversal on this copy only; Mos still smooths the wheel.
    if axes != Axes::default() {
        super::tap::reverse_wheel_axes(&copy, axes.x, axes.y);
    }
    OFFERED.fetch_add(1, Ordering::Relaxed);
    Some(copy)
}

fn mark_received_scroll(event: &CGEvent, active: bool) -> bool {
    let tag = CGEvent::integer_value_field(Some(event), CGEventField::EventSourceUserData);
    active && tag == super::inject::MAGIC && own_scroll_type(event) && replace_scroll_tag(event, SMOOTH_MARKER)
}

fn replace_scroll_tag(event: &CGEvent, tag: i64) -> bool {
    // Core Graphics caches field values on reads. Replace the event's source
    // with a copy so the original shared source keeps its own marker.
    let Some(source) = CGEvent::new_source_from_event(Some(event)) else {
        return false;
    };
    CGEventSource::set_user_data(Some(&source), tag);
    CGEvent::set_source(Some(event), Some(&source));
    true
}

fn own_scroll_type(event: &CGEvent) -> bool {
    CGEvent::r#type(Some(event)) == CGEventType::ScrollWheel
        && CGEvent::integer_value_field(Some(event), CGEventField::EventSourceUnixProcessID)
            == i64::from(std::process::id())
}

pub(super) fn own_scroll(event: &CGEvent, tag: i64) -> bool {
    tag == SMOOTH_MARKER && own_scroll_type(event)
}

#[cfg(test)]
mod tests {
    use super::*;
    use oink_foundation::Point;
    use oink_foundation::input::ScrollUnit;

    fn wheel() -> CapturedEvent {
        CapturedEvent {
            physical: true,
            source: SourceKind::Mouse,
            cursor: None,
            time_us: 123,
            event: InputEvent::Scroll {
                dx: 4.5,
                dy: -9.,
                unit: ScrollUnit::Line,
                phase: ScrollPhase::None,
                wheel_steps: Some(Point::new(1., -2.)),
            },
        }
    }

    #[test]
    fn source_compensation_keeps_local_event_and_reverses_both_wire_representations() {
        let original = wheel();
        for x in [false, true] {
            for y in [false, true] {
                let forwarded = apply_direction(&original, Axes { x, y });
                let InputEvent::Scroll {
                    dx, dy, wheel_steps, ..
                } = forwarded.event
                else {
                    panic!()
                };
                let sx = if x { -1. } else { 1. };
                let sy = if y { -1. } else { 1. };
                assert_eq!(
                    (dx, dy, wheel_steps),
                    (4.5 * sx, -9. * sy, Some(Point::new(sx, -2. * sy)))
                );
                assert_eq!(original, wheel());
            }
        }
    }

    #[test]
    fn local_touchpad_and_phased_input_are_never_compensated() {
        let mut event = wheel();
        assert!(eligible_for_compensation(&event, true));
        assert!(!eligible_for_compensation(&event, false));
        event.source = SourceKind::Touchpad;
        assert!(!eligible_for_compensation(&event, true));
        event.source = SourceKind::Mouse;
        if let InputEvent::Scroll { phase, .. } = &mut event.event {
            *phase = ScrollPhase::Changed;
        }
        assert!(!eligible_for_compensation(&event, true));
    }

    #[test]
    fn app_rules_follow_global_axis_gates_and_inheritance() {
        let rule: AppRule = serde_json::from_str(
            r#"{"path":"/Example.app","inherit":false,"scroll":{"reverse":true,"reverseVertical":false}}"#,
        )
        .unwrap();
        assert_eq!(rule.axes(Axes { x: true, y: true }), Axes { x: true, y: false });
        assert_eq!(rule.axes(Axes::default()), Axes::default());
        let inherited: AppRule = serde_json::from_str(r#"{"path":"/Example.app"}"#).unwrap();
        assert_eq!(inherited.axes(Axes { x: false, y: true }), Axes { x: false, y: true });
    }

    #[test]
    fn compatible_marker_is_own_only_for_this_process_scrolls() {
        let event =
            CGEvent::new_scroll_wheel_event2(None, objc2_core_graphics::CGScrollEventUnit::Line, 2, 1, -2, 0).unwrap();
        CGEvent::set_integer_value_field(Some(&event), CGEventField::EventSourceUserData, SMOOTH_MARKER);
        for pid in [0, std::process::id(), std::process::id() + 1] {
            CGEvent::set_integer_value_field(Some(&event), CGEventField::EventSourceUnixProcessID, i64::from(pid));
            assert_eq!(own_scroll(&event, SMOOTH_MARKER), pid == std::process::id());
        }
        CGEvent::set_type(Some(&event), CGEventType::KeyDown);
        CGEvent::set_integer_value_field(
            Some(&event),
            CGEventField::EventSourceUnixProcessID,
            i64::from(std::process::id()),
        );
        assert!(!own_scroll(&event, SMOOTH_MARKER));
    }

    #[test]
    fn received_wheel_keeps_native_payload_and_only_changes_own_tag_while_mos_is_active() {
        for active in [false, true] {
            for pid in [0, std::process::id(), std::process::id() + 1] {
                let event = CGEvent::new_scroll_wheel_event2(
                    None,
                    objc2_core_graphics::CGScrollEventUnit::Pixel,
                    2,
                    -32,
                    16,
                    0,
                )
                .unwrap();
                CGEvent::set_integer_value_field(Some(&event), CGEventField::ScrollWheelEventIsContinuous, 1);
                CGEvent::set_integer_value_field(Some(&event), CGEventField::ScrollWheelEventScrollPhase, 2);
                CGEvent::set_integer_value_field(Some(&event), CGEventField::ScrollWheelEventMomentumPhase, 1);
                let payload = || {
                    (
                        CGEvent::double_value_field(Some(&event), CGEventField::ScrollWheelEventPointDeltaAxis1),
                        CGEvent::double_value_field(Some(&event), CGEventField::ScrollWheelEventPointDeltaAxis2),
                        CGEvent::timestamp(Some(&event)),
                        CGEvent::flags(Some(&event)),
                        CGEvent::location(Some(&event)),
                        CGEvent::integer_value_field(Some(&event), CGEventField::ScrollWheelEventIsContinuous),
                        CGEvent::integer_value_field(Some(&event), CGEventField::ScrollWheelEventScrollPhase),
                        CGEvent::integer_value_field(Some(&event), CGEventField::ScrollWheelEventMomentumPhase),
                        CGEvent::integer_value_field(Some(&event), CGEventField::EventTargetUnixProcessID),
                    )
                };
                let before = payload();
                CGEvent::set_integer_value_field(
                    Some(&event),
                    CGEventField::EventSourceUserData,
                    super::super::inject::MAGIC,
                );
                CGEvent::set_integer_value_field(Some(&event), CGEventField::EventSourceUnixProcessID, i64::from(pid));
                assert_eq!(CGEvent::r#type(Some(&event)), CGEventType::ScrollWheel);
                assert_eq!(
                    CGEvent::integer_value_field(Some(&event), CGEventField::EventSourceUnixProcessID),
                    i64::from(pid)
                );
                mark_received_scroll(&event, active);
                assert_eq!(
                    CGEvent::integer_value_field(Some(&event), CGEventField::EventSourceUserData),
                    if active && pid == std::process::id() {
                        SMOOTH_MARKER
                    } else {
                        super::super::inject::MAGIC
                    }
                );
                assert_eq!(payload(), before);
            }
        }
    }

    #[test]
    fn annotated_handoff_copies_eligible_wheels_and_keeps_the_original_as_fallback() {
        // SAFETY: getppid takes no arguments and only reads the process ID.
        let target = i64::from(unsafe { libc::getppid() });
        for (submitted, pid, active, age, flags, phase, expects_handoff) in [
            (true, target, true, 2, CGEventFlags::MaskShift, 0, true),
            (true, 0, true, 2, CGEventFlags(0), 0, false),
            (true, -1, true, 2, CGEventFlags(0), 0, false),
            (true, i64::from(i32::MAX), true, 2, CGEventFlags(0), 0, false),
            (true, i64::from(std::process::id()), true, 2, CGEventFlags(0), 0, false),
            (true, target, false, 2, CGEventFlags(0), 0, false),
            (true, target, true, WHEEL_HANDOFF_NS + 1, CGEventFlags(0), 0, false),
            (true, target, true, 2, CGEventFlags::MaskControl, 0, false),
            (true, target, true, 2, CGEventFlags(0), 2, false),
            (false, target, true, 2, CGEventFlags(0), 0, false),
        ] {
            clear_pending_wheels();
            let event =
                CGEvent::new_scroll_wheel_event2(None, objc2_core_graphics::CGScrollEventUnit::Pixel, 2, 30, -13, 0)
                    .unwrap();
            let pid_field = CGEventField::EventTargetUnixProcessID;
            let tag_field = CGEventField::EventSourceUserData;
            let phase_field = CGEventField::ScrollWheelEventScrollPhase;
            let fields = |event: &CGEvent| {
                (
                    CGEvent::integer_value_field(Some(event), pid_field),
                    CGEvent::integer_value_field(Some(event), phase_field),
                    CGEvent::double_value_field(Some(event), CGEventField::ScrollWheelEventPointDeltaAxis1),
                    CGEvent::double_value_field(Some(event), CGEventField::ScrollWheelEventPointDeltaAxis2),
                    CGEvent::flags(Some(event)),
                    CGEvent::location(Some(event)),
                    CGEvent::timestamp(Some(event)),
                )
            };
            CGEvent::set_integer_value_field(Some(&event), pid_field, pid);
            CGEvent::set_integer_value_field(Some(&event), tag_field, super::super::inject::MAGIC);
            CGEvent::set_integer_value_field(Some(&event), phase_field, phase);
            CGEvent::set_flags(Some(&event), flags);
            let stamp = super::super::tap::now_event_ns();
            CGEvent::set_timestamp(Some(&event), stamp);
            if submitted {
                submitted_wheel(stamp);
            }
            let original = fields(&event);
            prepare_scroll(&event, true);
            let copy = offer_wheel(&event, stamp + age, |pid| {
                assert_eq!(i64::from(pid), target);
                active.then_some(Axes { x: false, y: true })
            });
            assert_eq!(copy.is_some(), expects_handoff);
            if let Some(copy) = copy {
                assert_eq!(CGEvent::integer_value_field(Some(&copy), tag_field), 0);
                let mut compensated = original;
                compensated.2 = -compensated.2;
                assert_eq!(fields(&copy), compensated);
                super::super::tap::reverse_wheel_axes(&copy, false, true);
                assert_eq!(fields(&copy), original);
            }
            assert_eq!(CGEvent::integer_value_field(Some(&event), tag_field), SMOOTH_MARKER);
            assert_eq!(fields(&event), original);
            assert!(PENDING_WHEELS.with(|queue| queue.borrow().is_empty()));
        }
    }

    #[test]
    fn installed_but_paused_or_observation_only_mos_does_not_enable_compensation() {
        let mut tap = CGEventTapInformation {
            eventTapID: 1,
            tapPoint: CGEventTapLocation::AnnotatedSessionEventTap,
            options: CGEventTapOptions::Default,
            eventsOfInterest: 1 << CGEventType::ScrollWheel.0,
            tappingProcess: 100,
            processBeingTapped: 0,
            enabled: true,
            minUsecLatency: 0.,
            avgUsecLatency: 0.,
            maxUsecLatency: 0.,
        };
        assert!(mos_tap(&tap, &[100]));
        assert!(!mos_tap(&tap, &[101]));
        tap.enabled = false;
        assert!(!mos_tap(&tap, &[100]));
        tap.enabled = true;
        tap.options = CGEventTapOptions::ListenOnly;
        assert!(!mos_tap(&tap, &[100]));
        tap.options = CGEventTapOptions::Default;
        tap.eventsOfInterest = 1 << CGEventType::MouseMoved.0;
        assert!(!mos_tap(&tap, &[100]));
    }

    #[test]
    fn replacing_cached_scroll_identity_does_not_change_the_shared_injector_source() {
        let source = CGEventSource::new(objc2_core_graphics::CGEventSourceStateID::HIDSystemState).unwrap();
        CGEventSource::set_user_data(Some(&source), super::super::inject::MAGIC);
        let event =
            CGEvent::new_scroll_wheel_event2(Some(&source), objc2_core_graphics::CGScrollEventUnit::Line, 2, 1, 0, 0)
                .unwrap();
        // The Session tap has already read this tag before acknowledging it.
        assert_eq!(
            CGEvent::integer_value_field(Some(&event), CGEventField::EventSourceUserData),
            super::super::inject::MAGIC
        );
        mark_received_scroll(&event, true);
        let tag = CGEvent::integer_value_field(Some(&event), CGEventField::EventSourceUserData);
        assert!(own_scroll(&event, tag));
        assert_eq!(CGEventSource::user_data(Some(&source)), super::super::inject::MAGIC);
    }
}
