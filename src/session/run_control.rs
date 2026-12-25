//! Shared real-time run control state machine for pause/resume, physical user input priority,
//! decoupled action speed, and cooperative cancellation.

use std::time::Duration;

use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use crate::llm::config::ActionSpeed;

/// Shared thread-safe control state between `Session`, `AgentDriver`, and `PhysicalInputMonitor`.
#[derive(Debug)]
pub struct AgentRunControl {
    paused: watch::Sender<bool>,
    user_active: watch::Sender<bool>,
    action_speed: watch::Sender<ActionSpeed>,
    cancel: CancellationToken,
    priority_enabled: bool,
}

impl AgentRunControl {
    pub fn new(
        priority_enabled: bool,
        initial_speed: ActionSpeed,
        cancel: CancellationToken,
    ) -> Self {
        let (paused, _) = watch::channel(false);
        let (user_active, _) = watch::channel(false);
        let (action_speed, _) = watch::channel(initial_speed);
        Self {
            paused,
            user_active,
            action_speed,
            cancel,
            priority_enabled,
        }
    }

    pub fn priority_enabled(&self) -> bool {
        self.priority_enabled
    }

    pub fn cancel_token(&self) -> &CancellationToken {
        &self.cancel
    }

    pub fn pause(&self) {
        self.paused.send_replace(true);
    }

    pub fn resume(&self) {
        self.paused.send_replace(false);
    }

    pub fn is_paused(&self) -> bool {
        *self.paused.borrow()
    }

    pub fn set_user_active(&self, active: bool) {
        if *self.user_active.borrow() != active {
            self.user_active.send_replace(active);
        }
    }

    pub fn is_user_active(&self) -> bool {
        *self.user_active.borrow()
    }

    pub fn set_action_speed(&self, speed: ActionSpeed) {
        self.action_speed.send_replace(speed);
    }

    pub fn action_speed(&self) -> ActionSpeed {
        *self.action_speed.borrow()
    }

    pub fn subscribe_paused(&self) -> watch::Receiver<bool> {
        self.paused.subscribe()
    }

    pub fn subscribe_user_active(&self) -> watch::Receiver<bool> {
        self.user_active.subscribe()
    }

    /// Returns `true` if `wait_ready(is_acting_input)` would currently block.
    pub fn is_blocked(&self, is_acting_input: bool) -> bool {
        self.is_paused() || (is_acting_input && self.priority_enabled && self.is_user_active())
    }

    /// Wait until execution is permitted (not paused, and for acting inputs not yielding to
    /// physical user input). Returns `true` when ready, or `false` if cancelled.
    pub async fn wait_ready(&self, is_acting_input: bool) -> bool {
        let mut paused_rx = self.subscribe_paused();
        let mut user_active_rx = self.subscribe_user_active();
        loop {
            if self.cancel.is_cancelled() {
                return false;
            }
            if *paused_rx.borrow_and_update() {
                tokio::select! {
                    biased;
                    _ = self.cancel.cancelled() => return false,
                    res = paused_rx.changed() => {
                        if res.is_err() {
                            return !self.cancel.is_cancelled();
                        }
                    }
                }
                continue;
            }
            if is_acting_input && self.priority_enabled && *user_active_rx.borrow_and_update() {
                tokio::select! {
                    biased;
                    _ = self.cancel.cancelled() => return false,
                    res = user_active_rx.changed() => {
                        if res.is_err() {
                            return !self.cancel.is_cancelled();
                        }
                    }
                    _ = tokio::time::sleep(Duration::from_millis(2000)) => {}
                }
                continue;
            }
            return true;
        }
    }

    /// Interruptible inter-action pacing sleep. Returns `false` if cancelled.
    pub async fn sleep_pacing(&self, ms: u64) -> bool {
        if ms == 0 {
            return !self.cancel.is_cancelled();
        }
        tokio::select! {
            biased;
            _ = self.cancel.cancelled() => false,
            _ = tokio::time::sleep(Duration::from_millis(ms)) => !self.cancel.is_cancelled(),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    #[tokio::test]
    async fn pause_blocks_wait_ready_until_resumed() {
        let rc = Arc::new(AgentRunControl::new(
            true,
            ActionSpeed::Balanced,
            CancellationToken::new(),
        ));
        rc.pause();
        assert!(rc.is_paused());

        let rc_wait = rc.clone();
        let waiter = tokio::spawn(async move { rc_wait.wait_ready(false).await });

        // Must remain blocked while paused.
        let timed_out = tokio::time::timeout(Duration::from_millis(40), async {
            while !waiter.is_finished() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
        assert!(timed_out.is_err(), "wait_ready should block while paused");

        rc.resume();
        let ready = tokio::time::timeout(Duration::from_millis(500), waiter)
            .await
            .expect("wait_ready should wake after resume")
            .expect("task should not panic");
        assert!(ready);
    }

    #[tokio::test]
    async fn user_active_blocks_acting_input_but_allows_non_acting() {
        let rc = Arc::new(AgentRunControl::new(
            true,
            ActionSpeed::Balanced,
            CancellationToken::new(),
        ));
        rc.set_user_active(true);
        assert!(rc.is_user_active());

        // Non-acting commands pass immediately even while user is active.
        let non_acting = tokio::time::timeout(Duration::from_millis(200), rc.wait_ready(false))
            .await
            .expect("non-acting wait_ready should not block");
        assert!(non_acting);

        // Acting input blocks until user_active clears.
        let rc_wait = rc.clone();
        let waiter = tokio::spawn(async move { rc_wait.wait_ready(true).await });
        let timed_out = tokio::time::timeout(Duration::from_millis(40), async {
            while !waiter.is_finished() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
        assert!(
            timed_out.is_err(),
            "acting wait_ready should yield while user is active"
        );

        rc.set_user_active(false);
        let ready = tokio::time::timeout(Duration::from_millis(500), waiter)
            .await
            .expect("acting wait_ready should resume when user is idle")
            .expect("task should not panic");
        assert!(ready);
    }

    #[tokio::test]
    async fn cancel_unblocks_wait_ready_and_sleep_pacing_immediately() {
        let cancel = CancellationToken::new();
        let rc = Arc::new(AgentRunControl::new(
            true,
            ActionSpeed::Deliberate,
            cancel.clone(),
        ));
        rc.pause();

        let rc_wait = rc.clone();
        let waiter = tokio::spawn(async move { rc_wait.wait_ready(true).await });
        let rc_sleep = rc.clone();
        let sleeper = tokio::spawn(async move { rc_sleep.sleep_pacing(5_000).await });

        tokio::time::sleep(Duration::from_millis(20)).await;
        cancel.cancel();

        let ready = tokio::time::timeout(Duration::from_millis(500), waiter)
            .await
            .expect("wait_ready should abort on cancel")
            .expect("waiter should not panic");
        assert!(!ready);

        let slept = tokio::time::timeout(Duration::from_millis(500), sleeper)
            .await
            .expect("sleep_pacing should abort on cancel")
            .expect("sleeper should not panic");
        assert!(!slept);
    }

    #[tokio::test]
    async fn priority_disabled_ignores_user_active_and_pacing_reads_speed() {
        let cancel = CancellationToken::new();
        let rc = AgentRunControl::new(false, ActionSpeed::Deliberate, cancel.clone());
        rc.set_user_active(true);
        assert!(!rc.is_blocked(false));
        assert!(
            tokio::time::timeout(Duration::from_millis(100), rc.wait_ready(true))
                .await
                .expect("priority disabled must not yield on user_active")
        );

        assert_eq!(rc.action_speed().effective_action_delay_ms(), 300);
        rc.set_action_speed(ActionSpeed::Fast);
        assert_eq!(rc.action_speed(), ActionSpeed::Fast);
        assert!(rc.sleep_pacing(0).await);

        cancel.cancel();
        assert!(!rc.wait_ready(false).await);
        assert!(!rc.sleep_pacing(0).await);
    }
}
