//! Ephemeral toast semantics — the port of the store-side contract pinned by
//! the TS suite `tests/notify-toast.test.ts`: a toast appears immediately,
//! auto-clears after its window, a newer toast replaces the old one AND
//! resets the clear timer (no stale clear), and dismissal clears
//! immediately.

/// The auto-clear window (`TOAST_MS` in appStore.ts).
pub const TOAST_MS: u64 = 4_000;

/// One showing toast: an id (monotonic, also the stale-clear guard), its
/// text, and how much attention it asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Toast {
    pub id: u64,
    pub text: String,
    pub level: ToastLevel,
}

/// How much attention a toast asks for — the V2 `notice` severities
/// (`info` / `warning` / `error`), and the driver's own calls.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToastLevel {
    Info,
    Warning,
    Error,
}

impl ToastLevel {
    /// The auto-clear window. An error outlives an info line: a provider
    /// refusal names its way out at the end, and four seconds is gone before
    /// a user who looked away comes back.
    fn window_ms(self) -> u64 {
        match self {
            ToastLevel::Info => TOAST_MS,
            ToastLevel::Warning => 6_000,
            ToastLevel::Error => 10_000,
        }
    }
}

/// notify()/dismissToast() with the timer factored into a deadline the
/// caller polls ([`ToastState::expire`]) — `now_ms` stands in for
/// `Date.now()`.
#[derive(Debug, Default)]
pub struct ToastState {
    toast: Option<Toast>,
    next_id: u64,
    deadline_ms: u64,
}

impl ToastState {
    pub fn new() -> Self {
        Self::default()
    }

    /// notify(text): shows immediately, replacing any current toast; the new
    /// toast's own deadline replaces the old one's.
    pub fn notify(&mut self, now_ms: u64, text: &str) -> Toast {
        self.notify_level(now_ms, text, ToastLevel::Info)
    }

    /// notify(text) at a severity: the level tints the strip and sets the
    /// clear window.
    pub fn notify_level(&mut self, now_ms: u64, text: &str, level: ToastLevel) -> Toast {
        self.next_id += 1;
        let toast = Toast {
            id: self.next_id,
            text: text.to_string(),
            level,
        };
        self.deadline_ms = now_ms.saturating_add(level.window_ms());
        self.toast = Some(toast.clone());
        toast
    }

    pub fn current(&self) -> Option<&Toast> {
        self.toast.as_ref()
    }

    /// dismissToast(): clears immediately and cancels the timer.
    pub fn dismiss(&mut self) -> Option<Toast> {
        self.toast.take()
    }

    /// The clear-timer tick: clears the toast once its window has elapsed.
    /// Returns true when the toast expired NOW (the caller re-renders).
    pub fn expire(&mut self, now_ms: u64) -> bool {
        if self.toast.is_some() && now_ms >= self.deadline_ms {
            self.toast = None;
            true
        } else {
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Ports of tests/notify-toast.test.ts.

    #[test]
    fn notify_shows_a_toast_immediately_and_auto_clears_it() {
        let mut state = ToastState::new();
        assert_eq!(state.current(), None);
        state.notify(0, "downloading x");
        assert_eq!(state.current().unwrap().text, "downloading x");
        assert!(!state.expire(TOAST_MS - 1));
        assert_eq!(state.current().unwrap().text, "downloading x");
        assert!(state.expire(TOAST_MS));
        assert_eq!(state.current(), None);
    }

    #[test]
    fn a_newer_toast_replaces_the_older_one_and_survives_its_timer() {
        let mut state = ToastState::new();
        state.notify(0, "first");
        state.notify(3_000, "second");
        assert_eq!(state.current().unwrap().text, "second");
        // The first notify's deadline (0 + 4000) must NOT clear the newer
        // toast; only the newer one's own window (3000 + 4000) clears it.
        assert!(!state.expire(4_000));
        assert_eq!(state.current().unwrap().text, "second");
        assert!(!state.expire(6_999));
        assert_eq!(state.current().unwrap().text, "second");
        assert!(state.expire(7_000));
        assert_eq!(state.current(), None);
    }

    #[test]
    fn dismiss_clears_immediately_and_no_later_tick_resurrects_it() {
        let mut state = ToastState::new();
        state.notify(0, "hello");
        assert!(state.dismiss().is_some());
        assert_eq!(state.current(), None);
        // No pending timer fires on a later tick.
        assert!(!state.expire(10_000));
        assert_eq!(state.current(), None);
    }

    #[test]
    fn successive_toasts_carry_increasing_ids() {
        let mut state = ToastState::new();
        let a = state.notify(0, "a");
        let b = state.notify(1, "b");
        assert!(b.id > a.id);
    }

    #[test]
    fn an_error_toast_outlives_the_info_window() {
        let mut state = ToastState::new();
        let t = state.notify_level(0, "turn failed", ToastLevel::Error);
        assert_eq!(t.level, ToastLevel::Error);
        // The info window (4s) must not clear it…
        assert!(!state.expire(TOAST_MS));
        assert_eq!(state.current().unwrap().text, "turn failed");
        // …its own 10s window does.
        assert!(!state.expire(9_999));
        assert!(state.expire(10_000));
        assert_eq!(state.current(), None);

        // A plain notify stays an info toast on the 4s window.
        let t = state.notify(20_000, "info");
        assert_eq!(t.level, ToastLevel::Info);
        assert!(state.expire(24_000));
    }
}
