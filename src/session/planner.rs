//! Direct Skydive through the existing ordered text channel, using frames already shared.
use std::{sync::Mutex, time::Duration};

use anyhow::{Context, Result, ensure};
use serde_json::json;
use tokio::{
    sync::{Notify, oneshot},
    time::{Instant, sleep_until, timeout},
};

use super::{Packet, PlannerStatus, Session, SessionEvent, marker_text};
use crate::{
    config::{PLANNER_INTERVAL, PlannerConfig, ReviewChange},
    options::Options,
    protocol,
};

mod codex;
mod task;
use codex::{Call, Codex, Tool};
use task::{Dispatch, Task};

const HOLD: &str = "[Planner] Hold. Stop work, release held inputs and wait for a new directive.";

#[derive(Default)]
struct State {
    config: PlannerConfig,
    task: Option<Task>,
    session_notes: String,
    paused: bool,
    checking_safety: bool,
    confirming: bool,
    urgent: bool,
    requested: Option<oneshot::Sender<(u64, Vec<u8>)>>,
}

impl State {
    fn review_at(&self, last: Instant) -> Instant {
        if self.urgent {
            return last;
        }
        let mut seconds = self.config.interval_seconds;
        if self.config.review_on_report
            && self
                .task
                .as_ref()
                .is_some_and(|t| t.progress.new_reports != 0)
        {
            seconds = seconds.min(*PLANNER_INTERVAL.start());
        }
        last + Duration::from_secs(seconds)
    }

    fn review_summary(&self) -> String {
        let seconds = self.config.interval_seconds;
        if self.config.review_on_report && seconds > *PLANNER_INTERVAL.start() {
            format!("Reviews every {seconds}s, as early as 5s on reports.")
        } else {
            format!("Reviews every {seconds}s. Reports wait for the next review.")
        }
    }

    fn active(&self) -> bool {
        !self.paused
            && !self.checking_safety
            && !self.confirming
            && self
                .task
                .as_ref()
                .is_some_and(|task| task.waiting_for_user.is_none())
    }

    fn active_directive(&self) -> Option<&str> {
        if !self.active() {
            return None;
        }
        let directive = self.task.as_ref()?.directive.as_ref()?;
        directive.accepted.then_some(&directive.event_id)
    }
}

pub(super) struct Planner {
    model: Codex,
    state: Mutex<State>,
    changed: Notify,
    reschedule: Notify,
    pub(super) release: Notify,
}

pub(super) struct Sample {
    requested: oneshot::Sender<(u64, Vec<u8>)>,
    jpeg: Vec<u8>,
}

impl Sample {
    pub(super) fn deliver(self, epoch: u64) {
        let _ = self.requested.send((epoch, self.jpeg));
    }
}

impl Planner {
    pub(super) fn new(opts: &Options) -> Option<Self> {
        if !opts.planner_enabled() {
            return None;
        }
        let mut state = State {
            config: opts.planner_config(),
            session_notes: opts.session_context().unwrap_or_default().to_owned(),
            ..Default::default()
        };
        if !opts.prompt().trim().is_empty() {
            state.task = Some(Task {
                goal: opts.prompt().trim().to_owned(),
                ..Task::default()
            });
        }
        Some(Self {
            model: Codex::default(),
            state: Mutex::new(state),
            changed: Notify::new(),
            reschedule: Notify::new(),
            release: Notify::new(),
        })
    }

    pub(super) fn sample(&self, frame: &crate::frame::VideoFrame) -> Option<Sample> {
        let requested = self.state.lock().unwrap().requested.take()?;
        if requested.is_closed() {
            return None;
        }
        let jpeg = frame.clone().into_jpeg_bytes().ok()?.to_vec();
        Some(Sample { requested, jpeg })
    }

    // A correction immediately retires the old directive, including commands queued under it.
    fn revise(&self, update: impl FnOnce(&mut State)) -> bool {
        let mut state = self.state.lock().unwrap();
        update(&mut state);
        let held = state.task.as_mut().is_some_and(Task::hold);
        if held {
            self.release.notify_one();
        }
        state.urgent = true;
        self.changed.notify_one();
        held
    }

    fn status(&self) -> String {
        let state = self.state.lock().unwrap();
        if state.paused {
            if state.task.is_some() {
                return "Paused. Goal and updates queued. Type /planner resume to continue.".into();
            }
            return "Paused. Type /planner resume to continue.".into();
        }
        let Some(task) = &state.task else {
            return "Waiting for a typed goal.".into();
        };
        if let Some(question) = &task.waiting_for_user {
            return question.clone();
        }
        match &task.directive {
            Some(d) if d.accepted => format!("Active directive — {}", d.text),
            Some(d) => format!("Waiting for Skydive to accept — {}", d.text),
            None => "Planning. Skydive is on hold.".into(),
        }
    }

    pub(super) fn accepted(&self, event_id: &str) -> bool {
        self.state
            .lock()
            .unwrap()
            .task
            .as_mut()
            .is_some_and(|task| task.accept(event_id))
    }

    pub(super) fn directive_id(&self) -> Option<String> {
        self.state
            .lock()
            .unwrap()
            .active_directive()
            .map(str::to_owned)
    }

    pub(super) fn permits(&self, id: Option<&str>) -> bool {
        id.is_some() && self.state.lock().unwrap().active_directive() == id
    }

    pub(super) fn safety_started(&self) {
        self.state.lock().unwrap().checking_safety = true;
        self.changed.notify_one();
    }

    pub(super) fn safety_finished(&self, blocked: bool) {
        let mut state = self.state.lock().unwrap();
        state.checking_safety = false;
        if blocked {
            state.task = None;
            self.release.notify_one();
        }
        self.changed.notify_one();
    }

    pub(super) fn confirmation_started(&self) {
        self.state.lock().unwrap().confirming = true;
        self.changed.notify_one();
    }

    pub(super) fn confirmation_finished(&self, approved: bool) -> bool {
        let mut state = self.state.lock().unwrap();
        state.confirming = false;
        let stopped = !approved && state.task.as_ref().is_some_and(|t| t.directive.is_some());
        if stopped {
            state.task = None;
            self.release.notify_one();
        }
        self.changed.notify_one();
        stopped
    }

    pub(super) fn label(&self, text: &str) -> bool {
        let mut state = self.state.lock().unwrap();
        if let Some(task) = &mut state.task
            && task.directive.as_ref().is_some_and(|d| d.accepted)
            && task.progress.observe(text, false)
        {
            self.reschedule.notify_one();
            return true;
        }
        false
    }

    pub(super) fn command(
        &self,
        directive: Option<&str>,
        kind: &str,
        succeeded: bool,
        reply: Option<&str>,
    ) -> bool {
        let mut state = self.state.lock().unwrap();
        if matches!(kind, "computer.stop" | "computer.hangup") {
            state.paused = true;
            self.changed.notify_one();
        } else if let Some(task) = &mut state.task
            && task
                .directive
                .as_ref()
                .is_some_and(|d| Some(d.event_id.as_str()) == directive)
            && task.progress.command(kind, succeeded, reply)
        {
            self.reschedule.notify_one();
            return true;
        }
        false
    }

    async fn next_frame(&self) -> (u64, Vec<u8>) {
        loop {
            let (tx, rx) = oneshot::channel();
            self.state.lock().unwrap().requested = Some(tx);
            if let Ok(frame) = rx.await {
                return frame;
            }
            // The queued frame was dropped or superseded before transmission.
        }
    }

    pub(super) async fn run(&self, session: &Session<'_>) -> Result<()> {
        session.ready.subscribe().wait_for(|ready| *ready).await?;
        {
            let state = self.state.lock().unwrap();
            session.planner_log(&format!(
                "{} · {} Use /planner interval 30, /planner reports on|off, /planner status, pause or resume.",
                state.config.model, state.review_summary()
            ));
        }
        session.planner_notice(&self.status()).await?;
        let mut last_review = None;
        loop {
            let active = self.state.lock().unwrap().active();
            tokio::select! {
                biased;
                _ = self.changed.notified() => {}
                result = self.review(session, &mut last_review), if active => {
                    if let Err(error) = result {
                        let held = self.revise(|s| s.paused = true);
                        session.hold_if_needed(held).await?;
                        session.planner_notice(&format!("Review failed ({error}). Paused. Type /planner resume to retry.")).await?;
                    }
                }
            }
        }
    }

    // Reports and timing changes can move the deadline without canceling an in-flight turn.
    async fn wait_for_review(&self, last: Instant) {
        loop {
            let deadline = self.state.lock().unwrap().review_at(last);
            if deadline <= Instant::now() {
                return;
            }
            tokio::select! {
                _ = sleep_until(deadline) => {}
                _ = self.reschedule.notified() => {}
            }
        }
    }

    async fn review(&self, session: &Session<'_>, last_review: &mut Option<Instant>) -> Result<()> {
        if let Some(last) = *last_review {
            self.wait_for_review(last).await;
        }
        let (epoch, jpeg) = self.next_frame().await;
        if session.freshness.fresh_epoch() != Some(epoch) {
            return Ok(());
        }
        let (context, exchange, reports, config) = {
            let mut state = self.state.lock().unwrap();
            // The interval may have been lengthened while waiting for this frame.
            if last_review.is_some_and(|last| state.review_at(last) > Instant::now()) {
                return Ok(());
            }
            state.urgent = false;
            let Some(task) = &state.task else {
                return Ok(());
            };
            let context = json!({
                "platform":session.opts.mode,
                "session_context":session.opts.context(),
                "session_notes":state.session_notes,
                "elapsed_seconds":session.start.elapsed().as_secs(),
                "task":task
            });
            (
                context,
                task.exchange.clone(),
                task.progress.new_reports,
                state.config.clone(),
            )
        };
        *last_review = Some(Instant::now());
        let call = timeout(
            Duration::from_secs(25),
            self.model.review(&config, &context, exchange, &jpeg),
        )
        .await
        .context("Planner timed out")??;
        let permit = session.outgoing.reserve().await.context("Peer closed")?;
        if session.freshness.fresh_epoch() != Some(epoch) {
            return Ok(());
        }
        let outcome = self.apply(call, reports)?;
        if outcome.release {
            self.release.notify_one();
        }
        if let Some(event) = outcome.event {
            session.send_event(permit, event);
        } else {
            drop(permit);
        }
        if let Some(message) = outcome.notice {
            session.planner_notice(&message).await?;
        }
        Ok(())
    }

    fn apply(&self, mut call: Call, reports: u64) -> Result<Outcome> {
        let mut state = self.state.lock().unwrap();
        let task = state.task.as_mut().context("No current goal")?;
        let mut out = Outcome::default();
        if task.progress.new_reports > reports && call.tool == Tool::FinishTask {
            // Let the parent see a late blocker before declaring success.
            return Ok(out);
        }
        let result = match call.tool {
            Tool::SetDirective | Tool::MessageSkydive => {
                let directive = call.tool == Tool::SetDirective;
                ensure!(
                    directive || task.directive.is_some(),
                    "Cannot message without a directive"
                );
                let previous = if directive {
                    &task.directive
                } else {
                    &task.last_message
                };
                if previous
                    .as_ref()
                    .is_some_and(|d| d.text == call.text && d.accepted)
                {
                    "Already accepted. No duplicate sent."
                } else {
                    let label = if directive { "Directive" } else { "Message" };
                    let message = format!("{label}: {}", call.text);
                    let event = protocol::text_event(&format!("[Planner] {message}"));
                    let dispatch = Dispatch {
                        event_id: event["event_id"].as_str().unwrap().to_owned(),
                        text: std::mem::take(&mut call.text),
                        accepted: false,
                    };
                    if directive {
                        out.release = task.hold();
                        task.progress.directive_number += 1;
                        task.directive = Some(dispatch);
                    } else {
                        task.last_message = Some(dispatch);
                    }
                    out.event = Some(event);
                    out.notice = Some(message);
                    "Sent. Check the accepted flag and observations in the next snapshot."
                }
            }
            Tool::WaitForUpdate => {
                ensure!(task.directive.is_some(), "Cannot wait without a directive");
                "Kept the current directive."
            }
            Tool::AskUser | Tool::FinishTask => {
                out.release = task.hold();
                if out.release {
                    out.event = Some(protocol::text_event(HOLD));
                }
                if call.tool == Tool::FinishTask {
                    out.notice = Some(format!("Finished — {}", call.text));
                    state.task = None;
                    return Ok(out);
                }
                task.waiting_for_user = Some(call.text.clone());
                out.notice = Some(format!("Question for you — {}", call.text));
                "Asked the user and suspended work. Check the latest typed update."
            }
        };
        task.progress.new_reports -= reports;
        task.memory = std::mem::take(&mut call.memory);
        task.exchange = call.into_exchange(result);
        Ok(out)
    }
}

#[derive(Default)]
struct Outcome {
    event: Option<serde_json::Value>,
    notice: Option<String>,
    release: bool,
}

impl Session<'_> {
    pub(crate) fn planner_client(&self) -> Option<protocol::PlannerClient> {
        self.planner.as_ref().map(|p| p.model.client.clone())
    }

    fn planner_log(&self, message: &str) {
        let message = format!("[PLANNER] {}", marker_text(message));
        self.notify(SessionEvent::Log(message.clone()));
        if self.opts.ui {
            let _ = self
                .outgoing
                .try_send(Packet::Json(json!({"kind":"log","message":message})));
        } else {
            super::log(self.trace, &message);
        }
    }

    pub(super) async fn refresh_planner_activity(&self, planner: &Planner) -> Result<()> {
        if self.observer.is_none() && !self.opts.ui {
            return Ok(());
        }
        let activity = planner
            .state
            .lock()
            .unwrap()
            .task
            .as_ref()
            .map(Task::activity);
        if let Some(activity) = activity {
            if self.opts.ui {
                self.send(json!({"kind":"planner_activity","activity":activity}))
                    .await?;
            }
            self.notify(SessionEvent::PlannerActivity(activity));
        }
        Ok(())
    }

    pub(super) async fn planner_notice(&self, message: &str) -> Result<()> {
        let Some(planner) = &self.planner else {
            return Ok(());
        };
        let status = {
            let state = planner.state.lock().unwrap();
            PlannerStatus {
                model: state.config.model.clone(),
                activity: state.task.as_ref().map(Task::activity),
                text: marker_text(message),
                paused: state.paused,
                interval_seconds: state.config.interval_seconds,
                review_on_report: state.config.review_on_report,
                awaiting_reply: !state.paused
                    && state
                        .task
                        .as_ref()
                        .is_some_and(|t| t.waiting_for_user.is_some()),
            }
        };
        self.notify(SessionEvent::Planner(status.clone()));
        if self.opts.ui {
            self.send(json!({"kind":"planner","status":status})).await?;
        } else {
            super::log(self.trace, &format!("[PLANNER] {}", status.text));
        }
        Ok(())
    }

    async fn hold_if_needed(&self, held: bool) -> Result<()> {
        if held {
            self.confirm.resolve(None, false);
            self.event(protocol::text_event(HOLD)).await?;
        }
        Ok(())
    }

    pub(super) async fn update_session_context(&self, notes: &str) -> Result<()> {
        if let Some(planner) = &self.planner {
            let held = planner.revise(|s| s.session_notes = notes.to_owned());
            self.hold_if_needed(held).await?;
            self.planner_notice(&planner.status()).await
        } else {
            self.event(protocol::session_context_update_event(notes))
                .await
        }
    }

    pub(super) async fn update_planner_review(&self, change: ReviewChange) -> Result<()> {
        let Some(planner) = &self.planner else {
            return Ok(());
        };
        let summary = {
            let mut state = planner.state.lock().unwrap();
            if let Err(error) = state.config.apply_review_change(change) {
                self.planner_log(&error.to_string());
                return Ok(());
            }
            planner.reschedule.notify_one();
            state.review_summary()
        };
        self.planner_log(&summary);
        self.notify(SessionEvent::PlannerReview(change));
        if self.opts.ui {
            self.send(json!({"kind":"planner_setting","change":change}))
                .await?;
        }
        Ok(())
    }

    pub(super) async fn submit_text(&self, text: &str) -> Result<()> {
        let Some(planner) = &self.planner else {
            return self.event(protocol::text_event(text)).await;
        };
        let mut words = text.split_whitespace();
        let held = if words.next() == Some("/planner") {
            match (words.next(), words.next(), words.next()) {
                (Some("status"), None, None) => {
                    self.planner_log(&planner.state.lock().unwrap().review_summary());
                    return self.planner_notice(&planner.status()).await;
                }
                (Some("pause"), None, None) => planner.revise(|s| s.paused = true),
                (Some("resume"), None, None) => {
                    if !planner.state.lock().unwrap().paused {
                        return self.planner_notice(&planner.status()).await;
                    }
                    planner.revise(|s| s.paused = false)
                }
                (Some("interval"), Some(value), None) if let Ok(seconds) = value.parse() => {
                    return self
                        .update_planner_review(ReviewChange::IntervalSeconds(seconds))
                        .await;
                }
                (Some("reports"), Some(value @ ("on" | "off")), None) => {
                    return self
                        .update_planner_review(ReviewChange::ReviewOnReport(value == "on"))
                        .await;
                }
                _ => {
                    self.planner_log("Use /planner interval <5–3600>, /planner reports on|off, /planner status, /planner pause or /planner resume.");
                    return Ok(());
                }
            }
        } else {
            planner.revise(|s| s.task.get_or_insert_default().update(text))
        };
        self.hold_if_needed(held).await?;
        self.planner_notice(&planner.status()).await
    }
}

#[cfg(test)]
mod tests;
