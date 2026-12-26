use anyhow::{Context, Result, bail};
use evdev::{
    AbsInfo, AbsoluteAxisCode as Abs, AttributeSet, BusType, Device, EventType, InputEvent,
    InputId, KeyCode as Key, PropType, RelativeAxisCode as Rel, UinputAbsSetup, enumerate,
    uinput::VirtualDevice,
};
use linux_scroll_fix_core::{Axis, Config, MiddleClick, ScrollEngine};
use std::{
    io::ErrorKind,
    os::fd::AsRawFd,
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};

const OUTPUT_PREFIX: &str = "Linux Scroll Fix";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    pub path: PathBuf,
    pub name: String,
    pub vendor: u16,
    pub product: u16,
    pub usb_source: Option<String>,
    pub is_virtual: bool,
}

#[derive(Default)]
struct Discovery {
    available: Vec<Candidate>,
    busy_usb_sources: Vec<String>,
    busy_wheel_count: usize,
}

fn usb_source(phys: &str) -> Option<String> {
    let (device, _) = phys.split_once("/input")?;
    device.starts_with("usb-").then(|| device.to_owned())
}

fn virtual_input_path(sysfs_path: &Path) -> bool {
    sysfs_path.starts_with("/sys/devices/virtual/input")
}

fn is_virtual_input(event_path: &Path) -> bool {
    event_path
        .file_name()
        .and_then(|name| {
            std::fs::canonicalize(Path::new("/sys/class/input").join(name).join("device")).ok()
        })
        .is_some_and(|path| virtual_input_path(&path))
}

pub fn discover(config: &Config) -> Result<Vec<Candidate>> {
    Ok(scan(config)?.available)
}

fn scan(config: &Config) -> Result<Discovery> {
    let mut result = Discovery::default();
    for (path, mut device) in enumerate() {
        let name = device.name().unwrap_or("Unnamed input device").to_owned();
        if name.starts_with(OUTPUT_PREFIX) {
            continue;
        }
        let Some(rel) = device.supported_relative_axes() else {
            continue;
        };
        if !(rel.contains(Rel::REL_X) && rel.contains(Rel::REL_Y) && rel.contains(Rel::REL_WHEEL)) {
            continue;
        }
        let id = device.input_id();
        let is_virtual = is_virtual_input(&path);
        let source = if is_virtual {
            None
        } else {
            device.physical_path().and_then(usb_source)
        };
        if let Err(error) = device.grab() {
            // Only EBUSY indicates an existing exclusive owner, not EACCES or ENODEV.
            if error.raw_os_error() == Some(16) {
                result.busy_wheel_count += 1;
                if let Some(source) = source {
                    result.busy_usb_sources.push(source);
                }
            }
            tracing::debug!(
                device = %path.display(),
                %name,
                %error,
                "skipping wheel device already captured by another process"
            );
            continue;
        }
        if let Err(error) = device.ungrab() {
            tracing::warn!(
                device = %path.display(),
                %name,
                %error,
                "skipping wheel device that could not be released after availability check"
            );
            continue;
        }
        // Explicit physical-name filters remain supported. Remapper outputs are
        // identified by the kernel, not by application names or vendor IDs.
        if !is_virtual
            && !config.device_name_patterns.is_empty()
            && !config
                .device_name_patterns
                .iter()
                .any(|pattern| name.to_lowercase().contains(&pattern.to_lowercase()))
        {
            continue;
        }
        result.available.push(Candidate {
            path,
            name,
            vendor: id.vendor(),
            product: id.product(),
            usb_source: source,
            is_virtual,
        });
    }
    result.available.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(result)
}

fn select_candidate(discovery: &Discovery) -> Result<&Candidate> {
    let has_virtual = discovery.available.iter().any(|c| c.is_virtual);
    let is_captured_sibling = |candidate: &&Candidate| {
        candidate
            .usb_source
            .as_ref()
            .is_some_and(|source| discovery.busy_usb_sources.contains(source))
    };
    // A remapper may create its output after grabbing a receiver interface.
    // Never use the free sibling as a fallback during that gap.
    if !has_virtual && discovery.available.iter().any(|c| is_captured_sibling(&c)) {
        bail!("receiver mouse is captured; waiting for a safe upstream pointer");
    }
    let mut candidates: Vec<_> = discovery
        .available
        .iter()
        .filter(|candidate| !is_captured_sibling(candidate))
        .collect();
    // Keyboard-only remappers can expose an idle virtual pointer. With no
    // captured wheel source, a physical mouse must not be displaced by it.
    if discovery.busy_wheel_count == 0 && candidates.iter().any(|c| !c.is_virtual) {
        candidates.retain(|c| !c.is_virtual);
    }
    match candidates.as_slice() {
        [candidate] => Ok(candidate),
        [] => bail!("automatic selection found no safe wheel device"),
        _ => bail!(
            "automatic selection requires exactly one safe wheel device; found {}: {}",
            candidates.len(),
            candidates
                .iter()
                .map(|c| format!("{} ({})", c.path.display(), c.name))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

pub fn auto_device(config: &Config) -> Result<PathBuf> {
    // Remappers may start asynchronously. Allow enumeration and grabs to settle
    // without depending on a particular remapper service or kernel version.
    let started = Instant::now();
    let mut previous = None;
    let mut stable_since = Instant::now();
    loop {
        let discovery = scan(config)?;
        let selection = select_candidate(&discovery).cloned();
        let current = selection.as_ref().ok().cloned();
        if current != previous {
            stable_since = Instant::now();
            previous = current;
        }
        if started.elapsed() >= Duration::from_secs(2)
            && stable_since.elapsed() >= Duration::from_secs(1)
        {
            if let Ok(candidate) = &selection {
                tracing::info!(device = %candidate.path.display(), name = %candidate.name,
                    "automatically selected a stable wheel source");
                return Ok(candidate.path.clone());
            }
        }
        if started.elapsed() >= Duration::from_secs(10) {
            selection?;
            bail!("automatic wheel source did not stabilize within 10 seconds");
        }
        thread::sleep(Duration::from_millis(250));
    }
}

pub fn run(config: Config, path: &Path, grab: bool) -> Result<()> {
    if !grab {
        bail!("refusing to duplicate input without --grab; first test with --discover")
    }
    let mut source =
        Device::open(path).with_context(|| format!("cannot open {}", path.display()))?;
    verify_source(&source)?;
    source.set_nonblocking(true)?;
    let source_name = source.name().unwrap_or("Unnamed mouse").to_owned();
    let mut outputs = Outputs::new(&source, &config).context("cannot create uinput devices")?;
    // Outputs exist before the exclusive grab, so setup failure cannot remove the cursor.
    source.grab().context("cannot exclusively grab source")?;
    tracing::info!(device = %path.display(), name = source_name, "capturing mouse");

    let started = Instant::now();
    let frame_time = Duration::from_secs_f64(1.0 / config.target_hz as f64);
    let gesture_idle = Duration::from_secs_f64(config.gesture_idle_ms / 1000.0);
    let gesture_prime_units = config.gesture_prime_units;
    let mut next_frame = Instant::now();
    let mut wheel = WheelInput::new(&config);
    let mut drag = DragScroll::new(&config);
    let mut engine = ScrollEngine::new(config);
    let mut gesture = false;
    let mut last_scroll_input = None;
    let mut forwarded = Vec::new();
    let result = (|| -> Result<()> {
        loop {
            let deadline = if engine.active() || drag.has_movement() {
                Some(next_frame)
            } else if gesture && !drag.dragging() {
                last_scroll_input.map(|last| last + gesture_idle)
            } else {
                None
            };
            wait_for_input(&source, deadline)?;

            match source.fetch_events() {
                Ok(events) => {
                    for event in events {
                        if event.event_type() != EventType::SYNCHRONIZATION {
                            if !drag.collect(event, &mut forwarded) && !wheel.collect(event) {
                                forwarded.push(event);
                            }
                            continue;
                        }
                        // One report stays one report, so diagonal movement
                        // is not split into a horizontal and a vertical step.
                        if !forwarded.is_empty() {
                            outputs.forward(&forwarded)?;
                            forwarded.clear();
                        }
                        match drag.finish_report() {
                            DragChange::None => {}
                            DragChange::Click => {
                                outputs.forward(&[drag.click_event(1)])?;
                                outputs.forward(&[drag.click_event(0)])?;
                            }
                            DragChange::Start(direction) => {
                                engine.stop();
                                if gesture {
                                    outputs.end()?;
                                }
                                gesture = !drag.as_wheel;
                                if gesture {
                                    outputs.begin_drag(direction, gesture_prime_units)?;
                                }
                            }
                            DragChange::End { travel } => {
                                let rest = drag.take_movement();
                                if rest != 0 {
                                    drag.send(&mut outputs, rest)?;
                                }
                                if drag.as_wheel {
                                    // No virtual fingers to lift.
                                } else if travel >= MIN_LIFT_TRAVEL {
                                    // Lifting at once lets apps continue with
                                    // their own kinetic scrolling.
                                    outputs.end()?;
                                    gesture = false;
                                } else {
                                    // So short a touch could pass for a tap.
                                    last_scroll_input = Some(Instant::now());
                                }
                            }
                        }
                        for (axis, ticks) in wheel.finish_report() {
                            // The wheel turns easily while it is held down.
                            if ticks == 0.0 || drag.dragging() {
                                continue;
                            }
                            let now = Instant::now();
                            if !engine.active() {
                                next_frame = now;
                            }
                            last_scroll_input = Some(now);
                            engine.input(axis, ticks, elapsed_ms(started));
                        }
                    }
                }
                Err(error) if error.kind() == ErrorKind::WouldBlock => {}
                Err(error) => return Err(error.into()),
            }

            let now = Instant::now();
            if engine.active() && now >= next_frame {
                let frame = engine.frame(elapsed_ms(started));
                if frame.vertical != 0 || frame.horizontal != 0 {
                    if !gesture {
                        outputs.begin(frame.horizontal, frame.vertical, gesture_prime_units)?;
                        gesture = true;
                    }
                    outputs.scroll(frame.horizontal, frame.vertical)?;
                }
                next_frame = following_frame(next_frame, now, frame_time);
            }
            if drag.has_movement() && now >= next_frame {
                let movement = drag.take_movement();
                drag.send(&mut outputs, movement)?;
                next_frame = following_frame(next_frame, now, frame_time);
            }
            if gesture
                && !drag.dragging()
                && gesture_should_end(
                    engine.active(),
                    last_scroll_input.map(|last| now.duration_since(last)),
                    gesture_idle,
                )
            {
                outputs.end()?;
                gesture = false;
            }
        }
    })();
    if gesture {
        let _ = outputs.end();
    }
    let _ = source.ungrab();
    result
}

/// Sleep until the source has events or the deadline passes. Without a deadline
/// the process stays asleep, so an unused mouse costs no CPU time.
fn wait_for_input(source: &impl AsRawFd, deadline: Option<Instant>) -> Result<()> {
    let mut poll = libc::pollfd {
        fd: source.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    let timeout = deadline.map_or(-1, |deadline| {
        poll_timeout_ms(deadline.saturating_duration_since(Instant::now()))
    });
    // SAFETY: `poll` is one valid pollfd and its descriptor outlives the call.
    if unsafe { libc::poll(&mut poll, 1, timeout) } < 0 {
        let error = std::io::Error::last_os_error();
        if error.kind() != ErrorKind::Interrupted {
            return Err(error).context("cannot wait for source events");
        }
    }
    Ok(())
}

/// Round up: waking early would spin until the deadline is really reached.
fn poll_timeout_ms(remaining: Duration) -> i32 {
    remaining
        .as_nanos()
        .div_ceil(1_000_000)
        .min(i32::MAX as u128) as i32
}

/// Keep a steady rhythm, but do not catch up on frames missed by a long delay.
fn following_frame(planned: Instant, now: Instant, frame_time: Duration) -> Instant {
    let next = planned + frame_time;
    if next > now { next } else { now + frame_time }
}

const UNITS_PER_DETENT: f64 = 120.0;

/// Wheel movement of one axis within the current input report.
struct WheelAxis {
    axis: Axis,
    enabled: bool,
    detents: i32,
    high_res: i32,
    has_high_res: bool,
}

impl WheelAxis {
    fn new(axis: Axis, enabled: bool) -> Self {
        Self {
            axis,
            enabled,
            detents: 0,
            high_res: 0,
            has_high_res: false,
        }
    }

    /// The kernel reports the same movement twice: in detents and in 1/120
    /// detents. Use the fine value, unless this source has never sent one.
    fn take_ticks(&mut self) -> f64 {
        let ticks = if self.has_high_res {
            self.high_res as f64 / UNITS_PER_DETENT
        } else {
            self.detents as f64
        };
        self.detents = 0;
        self.high_res = 0;
        ticks
    }
}

struct WheelInput {
    vertical: WheelAxis,
    horizontal: WheelAxis,
}

impl WheelInput {
    fn new(config: &Config) -> Self {
        Self {
            vertical: WheelAxis::new(Axis::Vertical, config.vertical.enabled),
            horizontal: WheelAxis::new(Axis::Horizontal, config.horizontal.enabled),
        }
    }

    /// Returns false for events that must be passed on unchanged, including
    /// the wheel events of a disabled axis.
    fn collect(&mut self, event: InputEvent) -> bool {
        if event.event_type() != EventType::RELATIVE {
            return false;
        }
        let (axis, high_res) = match Rel(event.code()) {
            Rel::REL_WHEEL => (&mut self.vertical, false),
            Rel::REL_WHEEL_HI_RES => (&mut self.vertical, true),
            Rel::REL_HWHEEL => (&mut self.horizontal, false),
            Rel::REL_HWHEEL_HI_RES => (&mut self.horizontal, true),
            _ => return false,
        };
        if !axis.enabled {
            return false;
        }
        if high_res {
            axis.high_res += event.value();
            axis.has_high_res = true;
        } else {
            axis.detents += event.value();
        }
        true
    }

    fn finish_report(&mut self) -> [(Axis, f64); 2] {
        [&mut self.vertical, &mut self.horizontal].map(|axis| (axis.axis, axis.take_ticks()))
    }
}

/// Sideways movement, in mouse counts, that turns a held button into a drag.
/// Smaller movements still count as a click.
const DRAG_THRESHOLD: i32 = 20;
/// Drag distance after which lifting the virtual fingers cannot be a tap.
const MIN_LIFT_TRAVEL: f64 = 60.0;
/// High-resolution wheel units per mouse count when drags are sent as a wheel.
const DRAG_WHEEL_UNITS: i32 = 2;

#[derive(Debug, Clone, Copy, PartialEq)]
enum DragState {
    Idle,
    /// The press is held back until it is clear whether this is a click.
    Held {
        moved: i32,
    },
    Dragging {
        travel: f64,
    },
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum DragChange {
    None,
    Click,
    Start(i32),
    End { travel: f64 },
}

/// Horizontal scrolling by moving the mouse with the middle button held. The
/// pointer stays in place because its movement is not passed on meanwhile.
struct DragScroll {
    enabled: bool,
    /// Send wheel movement instead of a touchpad gesture.
    as_wheel: bool,
    /// Wheel units that do not add up to a whole detent yet.
    partial_detent: i32,
    /// Sent in place of the middle button.
    click_key: Key,
    speed: f64,
    state: DragState,
    change: DragChange,
    movement: f64,
}

impl DragScroll {
    fn new(config: &Config) -> Self {
        Self {
            enabled: config.drag_scroll,
            as_wheel: config.drag_scroll_wheel,
            partial_detent: 0,
            click_key: click_key(config),
            speed: config.drag_scroll_speed,
            state: DragState::Idle,
            change: DragChange::None,
            movement: 0.0,
        }
    }

    /// Returns true if the event was used here and must not be passed on.
    fn collect(&mut self, event: InputEvent, forwarded: &mut Vec<InputEvent>) -> bool {
        if event.event_type() == EventType::KEY && event.code() == Key::BTN_MIDDLE.0 {
            if !self.enabled || !self.button(event.value()) {
                forwarded.push(self.click_event(event.value()));
            }
            return true;
        }
        if !self.enabled {
            return false;
        }
        match event.event_type() {
            EventType::KEY => {
                // Another button makes this a chord: deliver the press first.
                if matches!(self.state, DragState::Held { .. }) && event.value() == 1 {
                    forwarded.push(self.click_event(1));
                    self.state = DragState::Idle;
                }
                false
            }
            EventType::RELATIVE if event.code() == Rel::REL_X.0 => self.sideways(event.value()),
            EventType::RELATIVE if event.code() == Rel::REL_Y.0 => self.state != DragState::Idle,
            _ => false,
        }
    }

    fn click_event(&self, value: i32) -> InputEvent {
        ev(EventType::KEY, self.click_key.0, value)
    }

    fn button(&mut self, value: i32) -> bool {
        match (value, self.state) {
            (1, DragState::Idle) => {
                self.state = DragState::Held { moved: 0 };
                self.movement = 0.0;
                self.partial_detent = 0;
                true
            }
            // A release after a chord belongs to the press already delivered.
            (_, DragState::Idle) => false,
            (0, DragState::Held { .. }) => {
                self.state = DragState::Idle;
                self.change = DragChange::Click;
                true
            }
            (0, DragState::Dragging { travel }) => {
                self.state = DragState::Idle;
                self.change = DragChange::End { travel };
                true
            }
            _ => true,
        }
    }

    fn sideways(&mut self, dx: i32) -> bool {
        match &mut self.state {
            DragState::Idle => return false,
            DragState::Held { moved } => {
                *moved += dx;
                if moved.abs() >= DRAG_THRESHOLD {
                    self.change = DragChange::Start(moved.signum());
                    self.state = DragState::Dragging { travel: 0.0 };
                }
            }
            DragState::Dragging { travel } => {
                let distance = dx as f64 * self.speed;
                *travel += distance.abs();
                self.movement += distance;
            }
        }
        true
    }

    fn finish_report(&mut self) -> DragChange {
        std::mem::replace(&mut self.change, DragChange::None)
    }

    fn dragging(&self) -> bool {
        matches!(self.state, DragState::Dragging { .. })
    }

    fn has_movement(&self) -> bool {
        self.dragging() && self.movement.abs() >= 1.0
    }

    fn take_movement(&mut self) -> i32 {
        let whole = self.movement.trunc();
        self.movement -= whole;
        whole as i32
    }

    fn send(&mut self, outputs: &mut Outputs, movement: i32) -> Result<()> {
        if self.as_wheel {
            outputs.forward(&self.wheel_events(movement))
        } else {
            outputs.scroll(movement, 0)
        }
    }

    /// The content follows the hand: moving right scrolls to the left. Like the
    /// kernel, report whole detents next to the high-resolution movement.
    fn wheel_events(&mut self, movement: i32) -> Vec<InputEvent> {
        let units = -movement * DRAG_WHEEL_UNITS;
        self.partial_detent += units;
        let detents = self.partial_detent / UNITS_PER_DETENT as i32;
        self.partial_detent %= UNITS_PER_DETENT as i32;
        let mut events = vec![ev(EventType::RELATIVE, Rel::REL_HWHEEL_HI_RES.0, units)];
        if detents != 0 {
            events.push(ev(EventType::RELATIVE, Rel::REL_HWHEEL.0, detents));
        }
        events
    }
}

fn click_key(config: &Config) -> Key {
    match config.middle_click {
        MiddleClick::Button => Key::BTN_MIDDLE,
        MiddleClick::Overview => Key::KEY_LEFTMETA,
    }
}

/// Wheel axes turned into gestures, which the virtual mouse must not offer.
fn converted_axes(config: &Config) -> Vec<Rel> {
    let mut axes = Vec::new();
    if config.vertical.enabled {
        axes.extend([Rel::REL_WHEEL, Rel::REL_WHEEL_HI_RES]);
    }
    if config.horizontal.enabled {
        axes.extend([Rel::REL_HWHEEL, Rel::REL_HWHEEL_HI_RES]);
    }
    axes
}

fn elapsed_ms(start: Instant) -> f64 {
    start.elapsed().as_secs_f64() * 1000.0
}

fn gesture_should_end(
    engine_active: bool,
    quiet_for: Option<Duration>,
    gesture_idle: Duration,
) -> bool {
    !engine_active && quiet_for.is_none_or(|quiet| quiet >= gesture_idle)
}

fn verify_source(device: &Device) -> Result<()> {
    let rel = device
        .supported_relative_axes()
        .context("source has no relative axes")?;
    if !(rel.contains(Rel::REL_X) && rel.contains(Rel::REL_Y) && rel.contains(Rel::REL_WHEEL)) {
        bail!("unsafe source: REL_X, REL_Y and REL_WHEEL are all required")
    }
    Ok(())
}

struct Outputs {
    mouse: VirtualDevice,
    touch: VirtualDevice,
    x: i32,
    y: i32,
    tracking: i32,
}

impl Outputs {
    const MIN: i32 = 0;
    const MAX: i32 = 8000;
    const START: i32 = 4000;
    const GAP: i32 = 400;
    const MARGIN: i32 = 600;
    /// Touches starting near the left or right edge may be rejected as a palm.
    const START_MARGIN_X: i32 = 1200;

    fn new(source: &Device, config: &Config) -> Result<Self> {
        let converted = converted_axes(config);
        // Preserve all source buttons and key mappings, including remappers
        // that combine keyboard shortcuts with a relative pointer.
        let mut rel = AttributeSet::<Rel>::new();
        if let Some(axes) = source.supported_relative_axes() {
            for axis in axes.iter() {
                if !converted.contains(&axis) {
                    rel.insert(axis);
                }
            }
        }
        if config.drag_scroll && config.drag_scroll_wheel {
            rel.insert(Rel::REL_HWHEEL);
            rel.insert(Rel::REL_HWHEEL_HI_RES);
        }
        let mut builder = VirtualDevice::builder()?
            .name("Linux Scroll Fix Mouse")
            .input_id(InputId::new(BusType::BUS_USB, 0x1d6b, 0x4d46, 1))
            .with_relative_axes(&rel)?;
        if let Some(source_keys) = source.supported_keys() {
            let mut keys: AttributeSet<Key> = source_keys.iter().collect();
            if keys.contains(Key::BTN_MIDDLE) {
                keys.insert(click_key(config));
            }
            builder = builder.with_keys(&keys)?;
        }
        let mouse = builder.build()?;

        let mut touch_keys = AttributeSet::<Key>::new();
        for key in [
            Key::BTN_TOUCH,
            Key::BTN_TOOL_FINGER,
            Key::BTN_TOOL_DOUBLETAP,
            Key::BTN_LEFT,
        ] {
            touch_keys.insert(key);
        }
        let mut props = AttributeSet::<PropType>::new();
        props.insert(PropType::POINTER);
        props.insert(PropType::BUTTONPAD);
        let xy = AbsInfo::new(0, Self::MIN, Self::MAX, 0, 0, 40);
        let slot = AbsInfo::new(0, 0, 1, 0, 0, 0);
        let tracking = AbsInfo::new(0, 0, 65535, 0, 0, 0);
        let mut builder = VirtualDevice::builder()?
            .name("Linux Scroll Fix Touchpad")
            .input_id(InputId::new(BusType::BUS_USB, 0x1d6b, 0x4d47, 1))
            .with_keys(&touch_keys)?
            .with_properties(&props)?;
        for (code, info) in [
            (Abs::ABS_X, xy),
            (Abs::ABS_Y, xy),
            (Abs::ABS_MT_SLOT, slot),
            (Abs::ABS_MT_TRACKING_ID, tracking),
            (Abs::ABS_MT_POSITION_X, xy),
            (Abs::ABS_MT_POSITION_Y, xy),
        ] {
            builder = builder.with_absolute_axis(&UinputAbsSetup::new(code, info))?;
        }
        let touch = builder.build()?;
        Ok(Self {
            mouse,
            touch,
            x: Self::START,
            y: Self::START,
            tracking: 100,
        })
    }

    fn forward(&mut self, events: &[InputEvent]) -> Result<()> {
        self.mouse.emit(events)?;
        Ok(())
    }

    fn begin(&mut self, dx: i32, dy: i32, prime_units: i32) -> Result<()> {
        self.tracking = (self.tracking + 2) % 65000;
        let prime_x = gesture_prime(dx, prime_units);
        let prime_y = gesture_prime(dy, prime_units);
        let start_x = self.x - prime_x;
        let start_y = self.y - prime_y;
        self.touch.emit(&[
            ev(EventType::KEY, Key::BTN_TOUCH.0, 1),
            ev(EventType::KEY, Key::BTN_TOOL_DOUBLETAP.0, 1),
            ev(EventType::ABSOLUTE, Abs::ABS_MT_SLOT.0, 0),
            ev(
                EventType::ABSOLUTE,
                Abs::ABS_MT_TRACKING_ID.0,
                self.tracking,
            ),
            ev(
                EventType::ABSOLUTE,
                Abs::ABS_MT_POSITION_X.0,
                start_x - Self::GAP,
            ),
            ev(EventType::ABSOLUTE, Abs::ABS_MT_POSITION_Y.0, start_y),
            ev(EventType::ABSOLUTE, Abs::ABS_MT_SLOT.0, 1),
            ev(
                EventType::ABSOLUTE,
                Abs::ABS_MT_TRACKING_ID.0,
                self.tracking + 1,
            ),
            ev(
                EventType::ABSOLUTE,
                Abs::ABS_MT_POSITION_X.0,
                start_x + Self::GAP,
            ),
            ev(EventType::ABSOLUTE, Abs::ABS_MT_POSITION_Y.0, start_y),
            ev(EventType::ABSOLUTE, Abs::ABS_X.0, start_x),
            ev(EventType::ABSOLUTE, Abs::ABS_Y.0, start_y),
        ])?;
        if prime_x != 0 || prime_y != 0 {
            self.emit_position(self.x, self.y)?;
        }
        Ok(())
    }

    /// Start where the drag has the most room before the fingers must return.
    fn begin_drag(&mut self, direction: i32, prime_units: i32) -> Result<()> {
        self.x = restart_position(direction, Self::MIN, Self::MAX, Self::START_MARGIN_X);
        self.y = Self::START;
        self.begin(direction, 0, prime_units)
    }

    fn emit_position(&mut self, x: i32, y: i32) -> Result<()> {
        self.touch.emit(&[
            ev(EventType::ABSOLUTE, Abs::ABS_MT_SLOT.0, 0),
            ev(EventType::ABSOLUTE, Abs::ABS_MT_POSITION_X.0, x - Self::GAP),
            ev(EventType::ABSOLUTE, Abs::ABS_MT_POSITION_Y.0, y),
            ev(EventType::ABSOLUTE, Abs::ABS_MT_SLOT.0, 1),
            ev(EventType::ABSOLUTE, Abs::ABS_MT_POSITION_X.0, x + Self::GAP),
            ev(EventType::ABSOLUTE, Abs::ABS_MT_POSITION_Y.0, y),
            ev(EventType::ABSOLUTE, Abs::ABS_X.0, x),
            ev(EventType::ABSOLUTE, Abs::ABS_Y.0, y),
        ])?;
        Ok(())
    }

    fn scroll(&mut self, dx: i32, dy: i32) -> Result<()> {
        let scaled_x = dx * 2;
        let scaled_y = dy * 2;
        let next_x = self.x + scaled_x;
        let next_y = self.y + scaled_y;
        if !(Self::MIN + Self::MARGIN..=Self::MAX - Self::MARGIN).contains(&next_x)
            || !(Self::MIN + Self::MARGIN..=Self::MAX - Self::MARGIN).contains(&next_y)
        {
            // A stationary finger at the virtual edge produces no scroll even
            // while the engine is active. End the gesture cleanly and resume
            // from the opposite edge so an arbitrarily long stream can flow.
            self.end()?;
            self.x = restart_position(scaled_x, Self::MIN, Self::MAX, Self::START_MARGIN_X);
            self.y = restart_position(scaled_y, Self::MIN, Self::MAX, Self::MARGIN);
            self.begin(0, 0, 0)?;
        }
        self.x += scaled_x;
        self.y += scaled_y;
        self.touch.emit(&[
            ev(EventType::ABSOLUTE, Abs::ABS_MT_SLOT.0, 0),
            ev(
                EventType::ABSOLUTE,
                Abs::ABS_MT_POSITION_X.0,
                self.x - Self::GAP,
            ),
            ev(EventType::ABSOLUTE, Abs::ABS_MT_POSITION_Y.0, self.y),
            ev(EventType::ABSOLUTE, Abs::ABS_MT_SLOT.0, 1),
            ev(
                EventType::ABSOLUTE,
                Abs::ABS_MT_POSITION_X.0,
                self.x + Self::GAP,
            ),
            ev(EventType::ABSOLUTE, Abs::ABS_MT_POSITION_Y.0, self.y),
            ev(EventType::ABSOLUTE, Abs::ABS_X.0, self.x),
            ev(EventType::ABSOLUTE, Abs::ABS_Y.0, self.y),
        ])?;
        Ok(())
    }

    fn end(&mut self) -> Result<()> {
        self.touch.emit(&[
            ev(EventType::ABSOLUTE, Abs::ABS_MT_SLOT.0, 0),
            ev(EventType::ABSOLUTE, Abs::ABS_MT_TRACKING_ID.0, -1),
            ev(EventType::ABSOLUTE, Abs::ABS_MT_SLOT.0, 1),
            ev(EventType::ABSOLUTE, Abs::ABS_MT_TRACKING_ID.0, -1),
            ev(EventType::KEY, Key::BTN_TOOL_DOUBLETAP.0, 0),
            ev(EventType::KEY, Key::BTN_TOUCH.0, 0),
        ])?;
        self.x = Self::START;
        self.y = Self::START;
        Ok(())
    }
}

fn restart_position(delta: i32, minimum: i32, maximum: i32, margin: i32) -> i32 {
    match delta.cmp(&0) {
        std::cmp::Ordering::Greater => minimum + margin,
        std::cmp::Ordering::Less => maximum - margin,
        std::cmp::Ordering::Equal => (minimum + maximum) / 2,
    }
}

fn gesture_prime(delta: i32, prime_units: i32) -> i32 {
    delta.signum() * prime_units
}

fn ev(kind: EventType, code: u16, value: i32) -> InputEvent {
    InputEvent::new(kind.0, code, value)
}

#[cfg(test)]
mod tests {
    use super::{
        Axis, Candidate, Config, Discovery, DragChange, DragScroll, EventType, InputEvent, Key,
        MiddleClick, Rel, WheelInput, converted_axes, ev, following_frame, gesture_prime,
        gesture_should_end, poll_timeout_ms, restart_position, select_candidate, usb_source,
        virtual_input_path, wait_for_input,
    };
    use std::{
        io::Write,
        os::unix::net::UnixStream,
        path::Path,
        time::{Duration, Instant},
    };

    fn physical(event: u8, phys: &str) -> Candidate {
        Candidate {
            path: format!("/dev/input/event{event}").into(),
            name: "Pointer".into(),
            vendor: 0x1234,
            product: 0x5678,
            usb_source: usb_source(phys),
            is_virtual: false,
        }
    }

    fn virtual_pointer(event: u8, name: &str) -> Candidate {
        Candidate {
            name: name.into(),
            is_virtual: true,
            ..physical(event, "")
        }
    }

    fn captured_receiver(available: Vec<Candidate>) -> Discovery {
        Discovery {
            available,
            busy_usb_sources: vec!["usb-controller-port1".into()],
            busy_wheel_count: 1,
        }
    }

    #[test]
    fn receiver_sibling_uses_any_remapper_output() {
        for name in [
            "keyd virtual pointer",
            "input-remapper output",
            "Custom Device",
        ] {
            let upstream = virtual_pointer(42, name);
            let discovery = captured_receiver(vec![
                physical(3, "usb-controller-port1/input2:1"),
                upstream.clone(),
            ]);
            assert_eq!(select_candidate(&discovery).unwrap(), &upstream);
        }
    }

    #[test]
    fn captured_receiver_waits_for_delayed_remapper() {
        let mut discovery = captured_receiver(vec![physical(3, "usb-controller-port1/input2:1")]);
        assert!(select_candidate(&discovery).is_err());
        let upstream = virtual_pointer(99, "Arbitrary Output");
        discovery.available.push(upstream.clone());
        assert_eq!(select_candidate(&discovery).unwrap(), &upstream);
    }

    #[test]
    fn unrelated_mouse_and_multiple_outputs_remain_ambiguous() {
        for available in [
            vec![
                physical(3, "usb-controller-port2/input0"),
                virtual_pointer(42, "Output"),
            ],
            vec![
                virtual_pointer(42, "Output A"),
                virtual_pointer(43, "Output B"),
            ],
        ] {
            assert!(select_candidate(&captured_receiver(available)).is_err());
        }
    }

    #[test]
    fn keyboard_only_remapper_does_not_displace_physical_mouse() {
        let mouse = physical(3, "usb-controller-port1/input0");
        let discovery = Discovery {
            available: vec![mouse.clone(), virtual_pointer(42, "keyd virtual pointer")],
            ..Discovery::default()
        };
        assert_eq!(select_candidate(&discovery).unwrap(), &mouse);
    }

    #[test]
    fn physical_names_and_ids_do_not_create_virtual_identity() {
        let mut mouse = physical(3, "usb-controller-port2/input0");
        mouse.name = "keyd virtual pointer".into();
        mouse.vendor = 0x0fac;
        mouse.product = 0x1ade;
        let discovery = captured_receiver(vec![mouse, virtual_pointer(42, "Output")]);
        assert!(select_candidate(&discovery).is_err());
    }

    #[test]
    fn no_remapper_supports_usb_bluetooth_and_other_pointer_names() {
        for (name, phys) in [
            ("Mouse", "usb-controller-port1/input0"),
            ("Trackball", "bluetooth-device"),
            ("Office Pointer", "serio0/input0"),
        ] {
            let mut mouse = physical(3, phys);
            mouse.name = name.into();
            let discovery = Discovery {
                available: vec![mouse.clone()],
                ..Discovery::default()
            };
            assert_eq!(select_candidate(&discovery).unwrap(), &mouse);
        }
        assert!(select_candidate(&Discovery::default()).is_err());
    }

    #[test]
    fn multiple_physical_mice_are_not_selected_arbitrarily() {
        let discovery = Discovery {
            available: vec![physical(3, ""), physical(4, "")],
            ..Discovery::default()
        };
        assert!(select_candidate(&discovery).is_err());
    }

    #[test]
    fn captured_non_usb_mouse_or_remapper_chain_uses_remaining_output() {
        let output = virtual_pointer(51, "Final Output");
        let discovery = Discovery {
            available: vec![output.clone()],
            busy_wheel_count: 2,
            ..Discovery::default()
        };
        assert_eq!(select_candidate(&discovery).unwrap(), &output);
    }

    #[test]
    fn virtual_identity_comes_from_sysfs_not_name_or_bus() {
        assert!(virtual_input_path(Path::new(
            "/sys/devices/virtual/input/input42"
        )));
        assert!(!virtual_input_path(Path::new(
            "/sys/devices/pci0000/input/input42"
        )));
        assert!(!virtual_input_path(Path::new(
            "/sys/devices/virtual/input-other/input42"
        )));
    }

    #[test]
    fn usb_interfaces_group_by_receiver_without_merging_ports() {
        assert_eq!(
            usb_source("usb-controller-port1/input1"),
            usb_source("usb-controller-port1/input2:1")
        );
        assert_ne!(
            usb_source("usb-controller-port1/input1"),
            usb_source("usb-controller-port2/input1")
        );
        assert_eq!(usb_source(""), None);
        assert_eq!(usb_source("bluetooth/input0"), None);
    }

    #[test]
    #[ignore = "requires access to /dev/uinput and /dev/input; emits no input events"]
    fn kernel_virtual_source_identity_and_forwarded_capabilities() {
        use super::{AttributeSet, Device, Key, Outputs, Rel, VirtualDevice, is_virtual_input};
        let mut keys = AttributeSet::<Key>::new();
        for key in [Key::BTN_LEFT, Key::BTN_MIDDLE, Key::BTN_TASK, Key::KEY_A] {
            keys.insert(key);
        }
        let mut axes = AttributeSet::<Rel>::new();
        for axis in [Rel::REL_X, Rel::REL_Y, Rel::REL_WHEEL] {
            axes.insert(axis);
        }
        let mut input = VirtualDevice::builder()
            .unwrap()
            .name("ScrollFix Capability Test")
            .with_keys(&keys)
            .unwrap()
            .with_relative_axes(&axes)
            .unwrap()
            .build()
            .unwrap();
        let path = input
            .enumerate_dev_nodes_blocking()
            .unwrap()
            .next()
            .unwrap()
            .unwrap();
        assert!(is_virtual_input(&path));
        let source = Device::open(path).unwrap();
        let config = Config {
            drag_scroll: true,
            drag_scroll_wheel: true,
            middle_click: MiddleClick::Overview,
            ..Config::default()
        };
        let mut output = Outputs::new(&source, &config).unwrap();
        let path = output
            .mouse
            .enumerate_dev_nodes_blocking()
            .unwrap()
            .next()
            .unwrap()
            .unwrap();
        let forwarded = Device::open(path).unwrap();
        let forwarded_keys = forwarded.supported_keys().unwrap();
        assert!(forwarded_keys.contains(Key::KEY_A));
        assert!(forwarded_keys.contains(Key::BTN_TASK));
        assert!(forwarded_keys.contains(Key::BTN_LEFT));
        assert!(forwarded_keys.contains(Key::KEY_LEFTMETA));
        let forwarded_axes = forwarded.supported_relative_axes().unwrap();
        assert!(forwarded_axes.contains(Rel::REL_X));
        assert!(forwarded_axes.contains(Rel::REL_Y));
        assert!(!forwarded_axes.contains(Rel::REL_WHEEL));
        assert!(forwarded_axes.contains(Rel::REL_HWHEEL_HI_RES));
    }

    #[test]
    fn recenter_restarts_on_the_opposite_side() {
        assert_eq!(restart_position(10, 0, 8000, 600), 600);
        assert_eq!(restart_position(-10, 0, 8000, 600), 7400);
        assert_eq!(restart_position(0, 0, 8000, 600), 4000);
    }

    #[test]
    fn slow_detents_keep_the_virtual_gesture_alive() {
        let idle = Duration::from_millis(1500);
        assert!(!gesture_should_end(
            false,
            Some(Duration::from_millis(500)),
            idle,
        ));
        assert!(!gesture_should_end(
            true,
            Some(Duration::from_millis(2000)),
            idle,
        ));
        assert!(gesture_should_end(
            false,
            Some(Duration::from_millis(1500)),
            idle,
        ));
    }

    #[test]
    fn gesture_primer_follows_the_first_tick_direction() {
        assert_eq!(gesture_prime(1, 48), 48);
        assert_eq!(gesture_prime(-1, 48), -48);
        assert_eq!(gesture_prime(0, 48), 0);
    }

    fn report(wheel: &mut WheelInput, events: &[(Rel, i32)]) -> (f64, f64) {
        for (axis, value) in events {
            assert!(wheel.collect(ev(EventType::RELATIVE, axis.0, *value)));
        }
        let [(Axis::Vertical, vertical), (Axis::Horizontal, horizontal)] = wheel.finish_report()
        else {
            panic!("unexpected axis order");
        };
        (vertical, horizontal)
    }

    #[test]
    fn plain_wheels_report_whole_detents() {
        let mut wheel = WheelInput::new(&Config::default());
        assert_eq!(report(&mut wheel, &[(Rel::REL_WHEEL, -1)]), (-1.0, 0.0));
        assert_eq!(report(&mut wheel, &[(Rel::REL_HWHEEL, 2)]), (0.0, 2.0));
        assert_eq!(report(&mut wheel, &[]), (0.0, 0.0));
    }

    #[test]
    fn high_resolution_movement_is_never_counted_twice() {
        let mut wheel = WheelInput::new(&Config::default());
        let detent = [(Rel::REL_WHEEL, 1), (Rel::REL_WHEEL_HI_RES, 120)];
        assert_eq!(report(&mut wheel, &detent), (1.0, 0.0));
        let step = [(Rel::REL_WHEEL_HI_RES, 15)];
        assert_eq!(report(&mut wheel, &step), (0.125, 0.0));
        // A detent reported separately repeats steps that were already used.
        assert_eq!(report(&mut wheel, &[(Rel::REL_WHEEL, 1)]), (0.0, 0.0));
    }

    #[test]
    fn a_disabled_axis_is_passed_through() {
        let mut config = Config::default();
        config.horizontal.enabled = false;
        let mut wheel = WheelInput::new(&config);
        assert!(!wheel.collect(ev(EventType::RELATIVE, Rel::REL_HWHEEL.0, 1)));
        assert!(!wheel.collect(ev(EventType::RELATIVE, Rel::REL_HWHEEL_HI_RES.0, 120)));
        assert!(wheel.collect(ev(EventType::RELATIVE, Rel::REL_WHEEL.0, 1)));
        assert_eq!(
            converted_axes(&config),
            [Rel::REL_WHEEL, Rel::REL_WHEEL_HI_RES]
        );
    }

    #[test]
    fn pointer_movement_is_not_wheel_input() {
        let mut wheel = WheelInput::new(&Config::default());
        assert!(!wheel.collect(ev(EventType::RELATIVE, Rel::REL_X.0, 5)));
        assert!(!wheel.collect(ev(EventType::KEY, 0x110, 1)));
    }

    #[test]
    fn waiting_ends_at_the_deadline_or_on_input() {
        let (reader, mut writer) = UnixStream::pair().unwrap();
        let started = Instant::now();
        let deadline = started + Duration::from_millis(30);
        wait_for_input(&reader, Some(deadline)).unwrap();
        assert!(Instant::now() >= deadline);
        writer.write_all(b"x").unwrap();
        // Would block forever if pending input did not wake it.
        wait_for_input(&reader, None).unwrap();
    }

    #[test]
    fn poll_timeouts_round_up() {
        assert_eq!(poll_timeout_ms(Duration::ZERO), 0);
        assert_eq!(poll_timeout_ms(Duration::from_micros(200)), 1);
        assert_eq!(poll_timeout_ms(Duration::from_micros(8333)), 9);
    }

    #[test]
    fn frames_keep_their_rhythm_without_catching_up() {
        let start = Instant::now();
        let frame = Duration::from_millis(8);
        let late = start + Duration::from_millis(1);
        assert_eq!(following_frame(start, late, frame), start + frame);
        let stalled = start + Duration::from_millis(100);
        assert_eq!(following_frame(start, stalled, frame), stalled + frame);
    }

    fn drag_scroll() -> DragScroll {
        DragScroll::new(&Config {
            drag_scroll: true,
            ..Config::default()
        })
    }

    fn overview(drag_scroll: bool) -> DragScroll {
        DragScroll::new(&Config {
            drag_scroll,
            middle_click: MiddleClick::Overview,
            ..Config::default()
        })
    }

    fn middle_button(value: i32) -> InputEvent {
        ev(EventType::KEY, Key::BTN_MIDDLE.0, value)
    }

    #[test]
    fn overview_opens_on_a_click_but_never_after_a_drag() {
        let mut drag = overview(true);
        assert_eq!(step(&mut drag, middle_button(1)).1, []);
        assert_eq!(
            step(&mut drag, middle_button(0)),
            (DragChange::Click, vec![])
        );
        assert_eq!(drag.click_event(1).code(), Key::KEY_LEFTMETA.0);

        // Even if the mouse returns to where the drag started.
        step(&mut drag, middle_button(1));
        step(&mut drag, moved(30));
        step(&mut drag, moved(-30));
        assert_eq!(
            step(&mut drag, middle_button(0)),
            (DragChange::End { travel: 30.0 }, vec![])
        );
    }

    #[test]
    fn overview_key_is_always_released() {
        let left = ev(EventType::KEY, Key::BTN_LEFT.0, 1);
        let mut drag = overview(true);
        step(&mut drag, middle_button(1));
        assert_eq!(
            step(&mut drag, left).1,
            [(Key::KEY_LEFTMETA.0, 1), (Key::BTN_LEFT.0, 1)]
        );
        assert_eq!(
            step(&mut drag, middle_button(0)).1,
            [(Key::KEY_LEFTMETA.0, 0)]
        );

        // It also works with drag scrolling turned off.
        let mut plain = overview(false);
        for value in [1, 0] {
            assert_eq!(
                step(&mut plain, middle_button(value)).1,
                [(Key::KEY_LEFTMETA.0, value)]
            );
        }
    }

    fn moved(x: i32) -> InputEvent {
        ev(EventType::RELATIVE, Rel::REL_X.0, x)
    }

    /// Feed one event as its own report; returns the change and what passes on.
    fn step(drag: &mut DragScroll, event: InputEvent) -> (DragChange, Vec<(u16, i32)>) {
        let mut forwarded = Vec::new();
        if !drag.collect(event, &mut forwarded) {
            forwarded.push(event);
        }
        let passed = forwarded.iter().map(|e| (e.code(), e.value())).collect();
        (drag.finish_report(), passed)
    }

    #[test]
    fn drag_scrolling_is_off_by_default() {
        let mut drag = DragScroll::new(&Config::default());
        let (change, passed) = step(&mut drag, middle_button(1));
        assert_eq!(change, DragChange::None);
        assert_eq!(passed, [(Key::BTN_MIDDLE.0, 1)]);
    }

    #[test]
    fn a_middle_click_with_a_slight_tremble_stays_a_click() {
        let mut drag = drag_scroll();
        for event in [middle_button(1), moved(7), moved(-3)] {
            assert_eq!(step(&mut drag, event), (DragChange::None, vec![]));
        }
        assert_eq!(
            step(&mut drag, middle_button(0)),
            (DragChange::Click, vec![])
        );
        // The pointer is free again.
        assert_eq!(step(&mut drag, moved(5)).1, [(Rel::REL_X.0, 5)]);
    }

    #[test]
    fn dragging_scrolls_sideways_and_locks_the_pointer() {
        let mut drag = drag_scroll();
        step(&mut drag, middle_button(1));
        assert_eq!(step(&mut drag, moved(-25)), (DragChange::Start(-1), vec![]));
        assert_eq!(step(&mut drag, moved(-40)), (DragChange::None, vec![]));
        let down = ev(EventType::RELATIVE, Rel::REL_Y.0, 30);
        assert_eq!(step(&mut drag, down), (DragChange::None, vec![]));
        assert!(drag.has_movement());
        assert_eq!(drag.take_movement(), -40);
        assert!(!drag.has_movement());
        assert_eq!(
            step(&mut drag, middle_button(0)),
            (DragChange::End { travel: 40.0 }, vec![])
        );
        assert!(!drag.dragging());
    }

    #[test]
    fn wheel_drags_report_fine_steps_and_whole_detents() {
        let mut drag = drag_scroll();
        let mut sent = |movement| -> Vec<(u16, i32)> {
            drag.wheel_events(movement)
                .iter()
                .map(|e| (e.code(), e.value()))
                .collect()
        };
        let fine = Rel::REL_HWHEEL_HI_RES.0;
        assert_eq!(sent(40), [(fine, -80)]);
        assert_eq!(sent(40), [(fine, -80), (Rel::REL_HWHEEL.0, -1)]);
        // 40 of 120 units are left over; turning back uses them up first.
        assert_eq!(sent(-20), [(fine, 40)]);
        assert_eq!(sent(-60), [(fine, 120), (Rel::REL_HWHEEL.0, 1)]);
    }

    #[test]
    fn slow_drags_keep_fractions() {
        let mut drag = drag_scroll();
        drag.speed = 0.25;
        step(&mut drag, middle_button(1));
        step(&mut drag, moved(20));
        let mut total = 0;
        for _ in 0..40 {
            step(&mut drag, moved(1));
            total += drag.take_movement();
        }
        assert_eq!(total, 10);
    }

    #[test]
    fn button_chords_are_delivered_in_order() {
        let mut drag = drag_scroll();
        step(&mut drag, middle_button(1));
        let left = ev(EventType::KEY, Key::BTN_LEFT.0, 1);
        assert_eq!(
            step(&mut drag, left).1,
            [(Key::BTN_MIDDLE.0, 1), (Key::BTN_LEFT.0, 1)]
        );
        assert_eq!(
            step(&mut drag, middle_button(0)),
            (DragChange::None, vec![(Key::BTN_MIDDLE.0, 0)])
        );
    }
}
