//! Host-side runtime for Logitech Spotlight visual effects and timer state.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use openlogi_core::hid::{PresenterEffect, PresenterSettings, PresenterTimerMode};
use openlogi_hid::DeviceRoute;
use openlogi_ipc::{Generation, OBSERVE_HOLD, PresenterObservation, PresenterOverlay};
use tokio::sync::{Notify, mpsc};
use tokio::time::Instant;
use tracing::debug;

use crate::runtime::HidppSessionId;

/// One firmware vibration request.
#[derive(Clone, Debug)]
pub struct PresenterHapticRequest {
    /// Presenter that should vibrate.
    pub route: DeviceRoute,
    /// User-facing intensity percentage (`0..=100`).
    pub intensity: u8,
}

enum PointerState {
    Held(HidppSessionId),
    Frozen(HidppSessionId, (i32, i32)),
}

#[derive(Clone, Copy)]
enum TimerKind {
    Countdown {
        deadline: Instant,
        warning_at: Option<Instant>,
    },
    Clock,
}

enum TimerState {
    Running { id: Generation, kind: TimerKind },
    Finished,
}

struct RuntimeState {
    generation: Generation,
    configured: PresenterSettings,
    selected_effect: PresenterEffect,
    active_route: Option<DeviceRoute>,
    effect: Option<PresenterEffect>,
    timer: Option<TimerState>,
    pointer: Option<PointerState>,
}

/// Shared host-rendered Spotlight state.
#[derive(Clone)]
pub struct PresenterManager {
    state: Arc<Mutex<RuntimeState>>,
    changed: Arc<Notify>,
    haptic_sender: Arc<Mutex<Option<mpsc::UnboundedSender<PresenterHapticRequest>>>>,
}

impl Default for PresenterManager {
    fn default() -> Self {
        let configured = PresenterSettings::default();
        Self {
            state: Arc::new(Mutex::new(RuntimeState {
                generation: 1,
                selected_effect: configured_effect(&configured),
                configured,
                active_route: None,
                effect: None,
                timer: None,
                pointer: None,
            })),
            changed: Arc::new(Notify::new()),
            haptic_sender: Arc::new(Mutex::new(None)),
        }
    }
}

impl PresenterManager {
    /// Show one visual effect until it is replaced or cancelled.
    pub fn show(&self, effect: PresenterEffect) {
        self.set_effect(Some(effect));
    }

    /// Toggle one visual effect when invoked as an ordinary action.
    pub fn toggle(&self, effect: PresenterEffect) {
        let active = self.lock().effect;
        self.set_effect((active != Some(effect)).then_some(effect));
    }

    /// Update settings used by all presenter actions.
    pub fn set_configured_settings(&self, mut settings: PresenterSettings) {
        settings.enabled_effects = settings.normalized_enabled_effects();
        settings.effect_order = settings.normalized_effect_order();
        settings.effect_size = settings.effect_size.clamp(50, 200);
        settings.effect_contrast = settings.effect_contrast.clamp(25, 100);
        settings.spotlight_radius = settings.spotlight_radius.clamp(40, 320);
        settings.magnifier_radius = settings.magnifier_radius.clamp(40, 260);
        settings.magnification = settings.normalized_magnification();
        settings.vibration_intensity = settings.vibration_intensity.min(100);
        settings.timer_mode = settings.normalized_timer_mode();

        let mut state = self.lock();
        if state.configured == settings {
            return;
        }
        let configured_effect_changed = state.configured.effect != settings.effect;
        let was_visible =
            state.effect.is_some() || matches!(state.timer, Some(TimerState::Running { .. }));
        if matches!(settings.timer_mode, PresenterTimerMode::Off) {
            state.timer = None;
        }
        state.configured = settings;
        if configured_effect_changed || !state.configured.effect_enabled(state.selected_effect) {
            state.selected_effect = configured_effect(&state.configured);
        }
        if was_visible {
            bump_locked(&mut state);
            drop(state);
            self.changed.notify_waiters();
        }
    }

    /// Attach the agent's firmware-haptic worker to presenter notifications.
    pub fn set_haptic_sender(&self, sender: mpsc::UnboundedSender<PresenterHapticRequest>) {
        *self
            .haptic_sender
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(sender);
    }

    /// Remember the route that generated the current presenter action.
    pub fn set_active_route(&self, route: DeviceRoute) {
        self.lock().active_route = Some(route);
    }

    /// Emit the one-shot low-battery vibration requested by an inventory edge.
    /// The caller owns edge de-duplication because inventory is device-scoped,
    /// while this manager owns the firmware-haptic channel.
    pub fn alert_low_battery(&self, route: DeviceRoute, settings: PresenterSettings) {
        if settings.low_battery_alert && settings.vibration_intensity > 0 {
            self.emit_haptic(PresenterHapticRequest {
                route,
                intensity: settings.vibration_intensity.min(100),
            });
        }
    }

    /// Whether the configured pointer action should first recenter the cursor.
    #[must_use]
    pub fn should_recenter(&self) -> bool {
        self.lock().configured.recenter_pointer
    }

    /// Whether this capture session owns the current top-button hold.
    #[must_use]
    pub(crate) fn pointer_is_held(&self, session: &HidppSessionId) -> bool {
        matches!(&self.lock().pointer, Some(PointerState::Held(owner)) if owner == session)
    }

    /// Show the currently configured effect as an ordinary action.
    pub fn show_configured(&self) {
        let effect = self.lock().selected_effect;
        self.toggle(effect);
    }

    /// Handle the physical top-button press edge.
    ///
    /// Double-click cycling arrives separately as the firmware's
    /// `SWITCH_HIGHLIGHTING` task; keeping press and cycle separate prevents
    /// one physical double-click from advancing twice.
    pub(crate) fn pointer_pressed(&self, session: &HidppSessionId) {
        let mut state = self.lock();
        // Freeze is a two-state interaction: the first release pins the
        // effect, and the next top-button press dismisses it. Without this
        // escape path a frozen overlay could only be cleared by quitting the
        // app or invoking a separately bound action.
        if matches!(&state.pointer, Some(PointerState::Frozen(owner, _)) if owner == session) {
            state.effect = None;
            state.pointer = None;
        } else {
            state.pointer = Some(PointerState::Held(session.clone()));
            state.effect = Some(state.selected_effect);
        }
        bump_locked(&mut state);
        drop(state);
        self.changed.notify_waiters();
    }

    /// Handle the top-button release edge.
    pub(crate) fn pointer_released(&self, session: &HidppSessionId, cursor: Option<(f64, f64)>) {
        let mut state = self.lock();
        if !matches!(&state.pointer, Some(PointerState::Held(owner)) if owner == session) {
            return;
        }
        if state.configured.freeze_effect
            && let Some(position) = cursor.and_then(rounded_position)
        {
            state.pointer = Some(PointerState::Frozen(session.clone(), position));
        } else {
            state.effect = None;
            state.pointer = None;
        }
        bump_locked(&mut state);
        drop(state);
        self.changed.notify_waiters();
    }

    /// Dismiss this session's visual on interruption without freezing it.
    pub(crate) fn cancel_pointer(&self, session: &HidppSessionId) {
        let mut state = self.lock();
        if !matches!(&state.pointer, Some(PointerState::Held(owner) | PointerState::Frozen(owner, _)) if owner == session)
        {
            return;
        }
        state.effect = None;
        state.pointer = None;
        bump_locked(&mut state);
        drop(state);
        self.changed.notify_waiters();
    }

    /// Advance to the next enabled effect.
    pub fn cycle_forward(&self) {
        self.cycle(CycleDirection::Forward);
    }

    /// Move to the previous enabled effect.
    pub fn cycle_backward(&self) {
        self.cycle(CycleDirection::Backward);
    }

    fn cycle(&self, direction: CycleDirection) {
        let mut state = self.lock();
        cycle_locked(&mut state, direction);
        bump_locked(&mut state);
        drop(state);
        self.changed.notify_waiters();
    }

    /// Start the timer on the first slide-navigation press. Later presses do
    /// not restart the countdown, even after it expires.
    pub fn start_configured_timer_once(&self) {
        self.start_configured_timer_with(TimerStart::FirstNavigation);
    }

    /// Start or restart the configured presentation timer.
    pub fn start_configured_timer(&self) {
        self.start_configured_timer_with(TimerStart::Explicit);
    }

    fn start_configured_timer_with(&self, start: TimerStart) {
        let (id, kind, haptic) = {
            let mut state = self.lock();
            if matches!(start, TimerStart::FirstNavigation) && state.timer.is_some() {
                return;
            }
            let kind = match state.configured.timer_mode {
                PresenterTimerMode::Countdown if state.configured.timer_seconds > 0 => {
                    let duration = Duration::from_secs(u64::from(state.configured.timer_seconds));
                    let deadline = Instant::now() + duration;
                    let warning = Duration::from_mins(5);
                    TimerKind::Countdown {
                        deadline,
                        warning_at: (duration > warning).then(|| deadline - warning),
                    }
                }
                PresenterTimerMode::CurrentTime => TimerKind::Clock,
                PresenterTimerMode::Off | PresenterTimerMode::Countdown => return,
            };
            let haptic = state.active_route.clone().and_then(|route| {
                (state.configured.haptic_alerts && state.configured.vibration_intensity > 0)
                    .then_some(PresenterHapticRequest {
                        route,
                        intensity: state.configured.vibration_intensity,
                    })
            });
            bump_locked(&mut state);
            let id = state.generation;
            state.timer = Some(TimerState::Running { id, kind });
            (id, kind, haptic)
        };
        self.changed.notify_waiters();
        let manager = self.clone();
        tokio::spawn(async move {
            let mut next_warning = match kind {
                TimerKind::Countdown { warning_at, .. } => warning_at,
                TimerKind::Clock => None,
            };
            loop {
                let now = Instant::now();
                let (wake, expired) = match kind {
                    TimerKind::Countdown { deadline, .. } => (
                        deadline
                            .min(now + Duration::from_millis(250))
                            .min(next_warning.unwrap_or(deadline)),
                        now >= deadline,
                    ),
                    TimerKind::Clock => (now + Duration::from_secs(1), false),
                };
                let warn = !expired && next_warning.is_some_and(|at| now >= at);
                let request = haptic.as_ref().filter(|_| expired || warn);
                if !manager.timer_tick(id, expired, request) {
                    return;
                }
                if warn {
                    next_warning = None;
                    continue;
                }
                tokio::time::sleep_until(wake).await;
            }
        });
    }

    /// Stop the current visual and timer.
    pub fn clear(&self) {
        let mut state = self.lock();
        state.effect = None;
        state.timer = None;
        state.pointer = None;
        bump_locked(&mut state);
        drop(state);
        self.changed.notify_waiters();
    }

    /// Wait for a state generation newer than `since`.
    pub async fn observe(&self, since: Generation) -> PresenterObservation {
        loop {
            let current = self.snapshot();
            if current.generation != since {
                return current;
            }
            let notified = self.changed.notified();
            if self.snapshot().generation != since {
                continue;
            }
            let _ = tokio::time::timeout(OBSERVE_HOLD, notified).await;
            if self.snapshot().generation == since {
                return self.snapshot();
            }
        }
    }

    fn snapshot(&self) -> PresenterObservation {
        let state = self.lock();
        let settings = state.configured;
        let timer = match &state.timer {
            Some(TimerState::Running { kind, .. }) => Some(*kind),
            None | Some(TimerState::Finished) => None,
        };
        PresenterObservation {
            generation: state.generation,
            overlay: (state.effect.is_some() || timer.is_some()).then(|| PresenterOverlay {
                effect: state.effect.unwrap_or(state.selected_effect),
                timer_remaining_ms: match timer {
                    Some(TimerKind::Countdown { deadline, .. }) => Some(
                        u32::try_from(
                            deadline
                                .saturating_duration_since(Instant::now())
                                .as_millis(),
                        )
                        .unwrap_or(u32::MAX),
                    ),
                    _ => None,
                },
                timer_current_time: matches!(timer, Some(TimerKind::Clock)),
                effect_size: settings.effect_size,
                effect_contrast: settings.effect_contrast,
                effect_color: settings.effect_color,
                magnifier_color: settings.magnifier_color,
                frozen_position: match &state.pointer {
                    Some(PointerState::Frozen(_, position)) => Some(*position),
                    _ => None,
                },
                cursor_control: settings.cursor_control,
                spotlight_radius: settings.spotlight_radius,
                magnifier_radius: settings.magnifier_radius,
                magnification: settings.normalized_magnification(),
                timer_only: state.effect.is_none(),
            }),
        }
    }

    fn set_effect(&self, effect: Option<PresenterEffect>) {
        let mut state = self.lock();
        state.effect = effect;
        if matches!(state.pointer, Some(PointerState::Frozen(..))) {
            state.pointer = None;
        }
        bump_locked(&mut state);
        drop(state);
        self.changed.notify_waiters();
    }

    /// Publish a tick only for the timer that still owns the state. The
    /// identity check and the alert enqueue are one transition.
    fn timer_tick(
        &self,
        id: Generation,
        expired: bool,
        request: Option<&PresenterHapticRequest>,
    ) -> bool {
        let mut state = self.lock();
        if !matches!(state.timer, Some(TimerState::Running { id: current, .. }) if current == id) {
            return false;
        }
        if let Some(request) = request {
            self.emit_haptic(request.clone());
        }
        if expired {
            state.timer = Some(TimerState::Finished);
        }
        bump_locked(&mut state);
        drop(state);
        self.changed.notify_waiters();
        !expired
    }

    fn emit_haptic(&self, request: PresenterHapticRequest) {
        let sender = self
            .haptic_sender
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        if sender.is_some_and(|sender| sender.send(request).is_err()) {
            debug!("presenter haptic worker unavailable");
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, RuntimeState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[derive(Clone, Copy)]
enum TimerStart {
    FirstNavigation,
    Explicit,
}

#[derive(Clone, Copy)]
enum CycleDirection {
    Forward,
    Backward,
}

fn bump_locked(state: &mut RuntimeState) {
    state.generation = state.generation.wrapping_add(1).max(1);
}

fn rounded_position((x, y): (f64, f64)) -> Option<(i32, i32)> {
    Some((rounded_coordinate(x)?, rounded_coordinate(y)?))
}

fn rounded_coordinate(value: f64) -> Option<i32> {
    let rounded = value.round();
    if !rounded.is_finite() || rounded < f64::from(i32::MIN) || rounded > f64::from(i32::MAX) {
        return None;
    }
    #[expect(
        clippy::cast_possible_truncation,
        reason = "the explicit finite i32-range check above makes this conversion safe"
    )]
    Some(rounded as i32)
}

fn configured_effect(settings: &PresenterSettings) -> PresenterEffect {
    if settings.effect_enabled(settings.effect) {
        settings.effect
    } else {
        settings
            .normalized_effect_order()
            .into_iter()
            .find(|effect| settings.effect_enabled(*effect))
            .unwrap_or(PresenterEffect::Highlight)
    }
}

fn cycle_locked(state: &mut RuntimeState, direction: CycleDirection) {
    let settings = state.configured;
    let effects = settings.normalized_effect_order();
    let current = state.effect.unwrap_or(state.selected_effect);
    let effect_is_visible = state.effect.is_some();
    let start = effects
        .iter()
        .position(|effect| *effect == current)
        .unwrap_or(0);
    let next = (1..=effects.len())
        .map(|offset| match direction {
            CycleDirection::Forward => effects[(start + offset) % effects.len()],
            CycleDirection::Backward => {
                effects[(start + effects.len() - offset % effects.len()) % effects.len()]
            }
        })
        .find(|effect| settings.effect_enabled(*effect))
        .unwrap_or(current);
    state.selected_effect = next;
    state.effect = effect_is_visible.then_some(next);
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{CycleDirection, PresenterManager, cycle_locked};
    use crate::runtime::HidppSessionId;
    use openlogi_core::hid::{PresenterEffect, PresenterSettings};
    use openlogi_hid::DeviceRoute;
    use tokio::sync::mpsc;

    fn active(manager: &PresenterManager) -> Option<PresenterEffect> {
        manager.snapshot().overlay?.pointer_effect()
    }

    #[test]
    fn press_is_momentary_by_default() {
        let session = HidppSessionId::new("presenter-a");
        let manager = PresenterManager::default();
        manager.pointer_pressed(&session);
        assert_eq!(active(&manager), Some(PresenterEffect::Highlight));
        manager.pointer_released(&session, Some((10.0, 20.0)));
        assert_eq!(active(&manager), None);
    }

    #[test]
    fn freeze_is_explicit() {
        let session = HidppSessionId::new("presenter-a");
        let manager = PresenterManager::default();
        let settings = PresenterSettings {
            freeze_effect: true,
            ..PresenterSettings::default()
        };
        manager.set_configured_settings(settings);
        manager.pointer_pressed(&session);
        manager.pointer_released(&session, Some((10.0, 20.0)));
        let overlay = manager.snapshot().overlay;
        assert_eq!(
            overlay.map(|value| value.frozen_position),
            Some(Some((10, 20)))
        );
    }

    #[test]
    fn freeze_without_a_cursor_dismisses_the_momentary_effect() {
        let session = HidppSessionId::new("presenter-a");
        let manager = PresenterManager::default();
        manager.set_configured_settings(PresenterSettings {
            freeze_effect: true,
            ..PresenterSettings::default()
        });
        manager.pointer_pressed(&session);
        manager.pointer_released(&session, None);
        assert_eq!(active(&manager), None);
    }

    #[tokio::test(start_paused = true)]
    async fn restarting_the_timer_leaves_only_one_five_minute_alert() {
        let manager = PresenterManager::default();
        let (sender, mut receiver) = mpsc::unbounded_channel();
        manager.set_haptic_sender(sender);
        let route = DeviceRoute::Direct {
            vendor_id: 0x046d,
            product_id: 0xb503,
        };
        manager.set_active_route(route.clone());
        manager.set_configured_settings(PresenterSettings {
            timer_seconds: 301,
            haptic_alerts: true,
            ..PresenterSettings::default()
        });

        manager.start_configured_timer();
        tokio::task::yield_now().await;
        manager.start_configured_timer();
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_secs(1)).await;
        tokio::task::yield_now().await;
        assert_eq!(receiver.try_recv().unwrap().route, route);
        assert!(
            receiver.try_recv().is_err(),
            "only the current timer may warn"
        );

        manager.set_active_route(DeviceRoute::Unifying {
            receiver_uid: "receiver-b".to_owned(),
            slot: 1,
        });
        tokio::time::advance(Duration::from_mins(5)).await;
        tokio::task::yield_now().await;
        assert_eq!(receiver.try_recv().unwrap().route, route);
        manager.start_configured_timer_once();
        assert!(manager.snapshot().overlay.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn a_presenter_countdown_and_pointer_hold_end_independently() {
        let manager = PresenterManager::default();
        let session = HidppSessionId::new("presenter-a");
        let mut settings = PresenterSettings {
            timer_seconds: 30,
            ..PresenterSettings::default()
        };
        manager.set_configured_settings(settings);
        manager.start_configured_timer_once();
        let timer = manager.snapshot().overlay.unwrap();
        assert_eq!(timer.pointer_effect(), None);
        assert_eq!(timer.timer_remaining_ms, Some(30_000));

        manager.pointer_pressed(&session);
        assert_eq!(active(&manager), Some(PresenterEffect::Highlight));
        manager.pointer_released(&session, None);
        assert_eq!(manager.snapshot().overlay.unwrap().pointer_effect(), None);

        tokio::time::advance(Duration::from_secs(10)).await;
        manager.start_configured_timer_once();
        assert_eq!(
            manager.snapshot().overlay.unwrap().timer_remaining_ms,
            Some(20_000)
        );
        manager.pointer_pressed(&session);
        settings.select_timer_mode(openlogi_core::hid::PresenterTimerMode::Off);
        manager.set_configured_settings(settings);
        let pointer = manager.snapshot().overlay.unwrap();
        assert_eq!(pointer.timer_remaining_ms, None);
        assert_eq!(pointer.pointer_effect(), Some(PresenterEffect::Highlight));
        manager.pointer_released(&session, None);
        assert!(manager.snapshot().overlay.is_none());
    }

    #[test]
    fn pressing_pointer_again_dismisses_a_frozen_effect() {
        let session = HidppSessionId::new("presenter-a");
        let manager = PresenterManager::default();
        manager.set_configured_settings(PresenterSettings {
            freeze_effect: true,
            ..PresenterSettings::default()
        });
        manager.pointer_pressed(&session);
        manager.pointer_released(&session, Some((10.0, 20.0)));
        assert!(active(&manager).is_some());

        manager.pointer_pressed(&session);
        manager.pointer_released(&session, Some((10.0, 20.0)));
        assert_eq!(active(&manager), None);
    }

    #[test]
    fn firmware_double_click_task_advances_after_the_first_release() {
        let session = HidppSessionId::new("presenter-a");
        let manager = PresenterManager::default();
        manager.pointer_pressed(&session);
        manager.pointer_released(&session, None);
        manager.cycle_forward();

        assert_eq!(active(&manager), None);
        manager.pointer_pressed(&session);
        assert_eq!(active(&manager), Some(PresenterEffect::Magnify));
    }

    #[test]
    fn cycled_effect_survives_the_next_config_refresh_and_press() {
        let session = HidppSessionId::new("presenter-a");
        let manager = PresenterManager::default();
        let mut settings = PresenterSettings::default();
        manager.set_configured_settings(settings);
        manager.cycle_forward();
        assert_eq!(active(&manager), None);

        settings.magnifier_radius += 1;
        manager.set_configured_settings(settings);
        manager.pointer_pressed(&session);

        assert_eq!(active(&manager), Some(PresenterEffect::Magnify));
    }

    #[test]
    fn explicit_default_effect_change_replaces_the_runtime_selection() {
        let session = HidppSessionId::new("presenter-a");
        let manager = PresenterManager::default();
        manager.cycle_forward();
        manager.set_configured_settings(PresenterSettings {
            effect: PresenterEffect::DigitalLaser,
            ..PresenterSettings::default()
        });
        manager.pointer_pressed(&session);

        assert_eq!(active(&manager), Some(PresenterEffect::DigitalLaser));
    }

    #[test]
    fn backward_cycle_skips_disabled_effects() {
        let manager = PresenterManager::default();
        let mut state = manager.lock();
        state.configured.enabled_effects =
            PresenterEffect::Highlight.bit() | PresenterEffect::DigitalLaser.bit();
        state.effect = Some(PresenterEffect::Highlight);
        cycle_locked(&mut state, CycleDirection::Backward);
        assert_eq!(state.effect, Some(PresenterEffect::DigitalLaser));
    }

    #[test]
    fn low_battery_alert_honors_toggle_and_intensity() {
        let manager = PresenterManager::default();
        let (sender, mut receiver) = mpsc::unbounded_channel();
        manager.set_haptic_sender(sender);
        let route = DeviceRoute::Direct {
            vendor_id: 0x046d,
            product_id: 0xb503,
        };

        manager.alert_low_battery(
            route.clone(),
            PresenterSettings {
                low_battery_alert: false,
                ..PresenterSettings::default()
            },
        );
        let Err(_) = receiver.try_recv() else {
            panic!("disabled low-battery alert must stay silent");
        };

        manager.alert_low_battery(
            route.clone(),
            PresenterSettings {
                low_battery_alert: true,
                vibration_intensity: 73,
                ..PresenterSettings::default()
            },
        );
        let Ok(request) = receiver.try_recv() else {
            panic!("enabled low-battery alert must vibrate");
        };
        assert_eq!(request.route, route);
        assert_eq!(request.intensity, 73);
    }
}
