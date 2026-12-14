use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, mpsc};
use xiks_core::rust_builder::{BuildProgress, BuildStage, ProgressSender};
use xiks_core::{CoreError, HostBridge, Result};
use xiks_types::{
    BuiltinAction, ButtonStyle, CardField, CardStatus, CardView, CommandInvocation, RichBuilder,
    RichText, UiButton, UiView,
};

const BUILD_DETAIL_EDIT_INTERVAL: Duration = Duration::from_millis(900);
const MAX_VISIBLE_COMPLETED_STEPS: usize = 8;

#[derive(Clone)]
enum ProgressTarget {
    Noop,
    Chat {
        chat_id: i64,
        message_id: i32,
    },
    InlineCard {
        session_id: String,
        back_buttons: Vec<UiButton>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BuilderStageKind {
    None,
    Cloning,
    CheckingToolchain,
    DownloadingToolchain,
    InspectingManifest,
    FetchingDeps,
    Building,
    Finalizing,
}

impl BuilderStageKind {
    fn from_progress(ev: &BuildProgress) -> Self {
        match &ev.stage {
            BuildStage::Cloning { .. } => Self::Cloning,
            BuildStage::CheckingToolchain => Self::CheckingToolchain,
            BuildStage::DownloadingToolchain => Self::DownloadingToolchain,
            BuildStage::InspectingManifest => Self::InspectingManifest,
            BuildStage::Building {
                crate_name: None, ..
            } => {
                let m = ev.message.trim();
                if m.starts_with("Updating ")
                    || m.starts_with("Fetching ")
                    || m.starts_with("Downloading ")
                    || m.starts_with("Downloaded ")
                    || m.starts_with("Locking ")
                    || m.starts_with("Blocking ")
                {
                    Self::FetchingDeps
                } else {
                    Self::Building
                }
            }
            BuildStage::Building {
                crate_name: Some(_),
                ..
            } => Self::Building,
            BuildStage::Finalizing => Self::Finalizing,
        }
    }
}

struct ProgressState {
    title: String,
    subtitle: Option<String>,
    completed_steps: Vec<String>,
    active_step: Option<String>,
    detail: Option<String>,
    builder_stage: BuilderStageKind,
    failed_step: Option<String>,
    failed_error: Option<String>,
    success_headline: Option<String>,
    success_details: Vec<(String, String, bool)>,
    last_edit: Option<Instant>,
    last_snapshot: String,
}

impl ProgressState {
    fn new(title: String, subtitle: Option<String>) -> Self {
        Self {
            title,
            subtitle,
            completed_steps: Vec::new(),
            active_step: None,
            detail: None,
            builder_stage: BuilderStageKind::None,
            failed_step: None,
            failed_error: None,
            success_headline: None,
            success_details: Vec::new(),
            last_edit: None,
            last_snapshot: String::new(),
        }
    }

    fn push_completed(&mut self, step: String) {
        if self
            .completed_steps
            .last()
            .is_some_and(|last| last == &step)
        {
            return;
        }
        self.completed_steps.push(step);
        if self.completed_steps.len() > MAX_VISIBLE_COMPLETED_STEPS {
            let drain_count = self.completed_steps.len() - MAX_VISIBLE_COMPLETED_STEPS;
            self.completed_steps.drain(..drain_count);
        }
    }

    fn advance_step(&mut self, next_step: String) {
        if self.active_step.as_deref() == Some(next_step.as_str()) {
            return;
        }
        if let Some(prev) = self.active_step.take() {
            self.push_completed(prev);
        }
        self.active_step = Some(next_step);
        self.detail = None;
    }

    fn render_chat_rich(&self) -> (String, RichText) {
        let mut b = RichBuilder::new();
        let mut snap = String::new();

        if let Some(headline) = &self.success_headline {
            b.text("✅ ").bold(headline);
            snap.push_str("OK:");
            snap.push_str(headline);
            for (label, value, is_code) in &self.success_details {
                b.newline().text(label).text(": ");
                if *is_code {
                    b.code(value);
                } else {
                    b.text(value);
                }
                snap.push('|');
                snap.push_str(label);
                snap.push('=');
                snap.push_str(value);
            }
            if !self.completed_steps.is_empty() {
                b.newline().text("━━━━━━━━━━━━━━━━━━");
                for step in &self.completed_steps {
                    b.newline().text("✔ ").text(step);
                    snap.push('|');
                    snap.push_str(step);
                }
            }
            return (snap, b.build());
        }

        if self.failed_error.is_some() {
            b.text("❌ ").bold(&self.title);
            snap.push_str("ERR:");
            snap.push_str(&self.title);
        } else {
            b.text("⏳ ").bold(&self.title);
            snap.push_str("RUN:");
            snap.push_str(&self.title);
        }

        if let Some(sub) = &self.subtitle {
            b.newline().text("📦 ").code(sub);
            snap.push('|');
            snap.push_str(sub);
        }

        b.newline().text("━━━━━━━━━━━━━━━━━━");

        for step in &self.completed_steps {
            b.newline().text("✅ ").text(step);
            snap.push('|');
            snap.push_str("done:");
            snap.push_str(step);
        }

        if let Some(failed) = &self.failed_step {
            b.newline().text("❌ ").text(failed);
            snap.push('|');
            snap.push_str("fail:");
            snap.push_str(failed);
        } else if let Some(active) = &self.active_step {
            b.newline().text("⏳ ").text(active);
            snap.push('|');
            snap.push_str("cur:");
            snap.push_str(active);
        }

        if let Some(detail) = &self.detail {
            b.newline().text("▸ ").code(detail);
            snap.push('|');
            snap.push_str("det:");
            snap.push_str(detail);
        }

        if let Some(err) = &self.failed_error {
            b.newline().text("▸ Причина: ").text(err);
            snap.push('|');
            snap.push_str("msg:");
            snap.push_str(err);
        }

        (snap, b.build())
    }

    fn render_inline_view(&self, back_buttons: &[UiButton]) -> (String, UiView) {
        let mut lines = Vec::new();
        for step in &self.completed_steps {
            lines.push(format!("✅ {step}"));
        }
        if let Some(failed) = &self.failed_step {
            lines.push(format!("❌ {failed}"));
        } else if let Some(active) = &self.active_step {
            lines.push(format!("⏳ {active}"));
        }
        if let Some(detail) = &self.detail {
            lines.push(format!("▸ {detail}"));
        }

        let status = if self.failed_error.is_some() {
            CardStatus::Error
        } else if self.success_headline.is_some() {
            CardStatus::Success
        } else {
            CardStatus::Warning
        };

        let mut fields = Vec::new();
        if let Some(sub) = &self.subtitle {
            fields.push(CardField {
                label: "Источник".into(),
                value: sub.clone(),
                code: true,
            });
        }
        if !lines.is_empty() {
            fields.push(CardField {
                label: "Этапы установки".into(),
                value: lines.join("\n"),
                code: false,
            });
        }
        if let Some(err) = &self.failed_error {
            fields.push(CardField {
                label: "Ошибка".into(),
                value: err.clone(),
                code: false,
            });
        }

        let mut nav_row = back_buttons.to_vec();
        nav_row.push(
            UiButton::builtin("✖️ Закрыть", BuiltinAction::Close).with_style(ButtonStyle::Danger),
        );
        let rows = if self.failed_error.is_some() {
            vec![nav_row]
        } else {
            Vec::new()
        };

        let snap = format!(
            "{:?}|{}|{}|{:?}",
            status,
            self.title,
            lines.join("\n"),
            self.failed_error
        );
        let view = UiView::Card(CardView {
            title: match status {
                CardStatus::Error => format!("❌ {}", self.title),
                CardStatus::Success => format!("✅ {}", self.title),
                _ => format!("⏳ {}", self.title),
            },
            status,
            description: self.failed_error.as_deref().map(RichText::plain),
            fields,
            collapsible_details: None,
            rows,
        });
        (snap, view)
    }
}

/// Live Telegram message / inline-UI progress logger for plugin installation and Cargo builds.
#[derive(Clone)]
pub struct InstallProgressTracker {
    host: HostBridge,
    target: ProgressTarget,
    state: Arc<Mutex<ProgressState>>,
}

impl InstallProgressTracker {
    pub fn noop(host: HostBridge, title: impl Into<String>) -> Self {
        Self {
            host,
            target: ProgressTarget::Noop,
            state: Arc::new(Mutex::new(ProgressState::new(title.into(), None))),
        }
    }

    /// Start tracking progress directly inside the chat message (editing outgoing commands or
    /// replying once and editing the reply). Returns a no-op tracker when piped (`inv.piped`).
    pub async fn start_chat(
        host: &HostBridge,
        inv: &CommandInvocation,
        title: impl Into<String>,
        subtitle: Option<String>,
        initial_step: impl Into<String>,
    ) -> Result<Self> {
        let title = title.into();
        if inv.piped {
            return Ok(Self::noop(host.clone(), title));
        }

        let mut init_state = ProgressState::new(title, subtitle);
        init_state.advance_step(initial_step.into());
        let (snap, initial_rich) = init_state.render_chat_rich();
        let sent = host
            .telegram_answer(&inv.message, &initial_rich, Default::default())
            .await?;
        init_state.last_snapshot = snap;
        init_state.last_edit = Some(Instant::now());

        Ok(Self {
            host: host.clone(),
            target: ProgressTarget::Chat {
                chat_id: sent.chat_id,
                message_id: sent.message_id,
            },
            state: Arc::new(Mutex::new(init_state)),
        })
    }

    /// Start tracking progress inside an active inline UI card session.
    pub async fn start_inline_card(
        host: &HostBridge,
        session_id: impl Into<String>,
        title: impl Into<String>,
        subtitle: Option<String>,
        initial_step: impl Into<String>,
        back_buttons: Vec<UiButton>,
    ) -> Result<Self> {
        let session_id = session_id.into();
        let mut init_state = ProgressState::new(title.into(), subtitle);
        init_state.advance_step(initial_step.into());
        let (snap, view) = init_state.render_inline_view(&back_buttons);
        host.ui_edit_view(&session_id, view).await?;
        init_state.last_snapshot = snap;
        init_state.last_edit = Some(Instant::now());

        Ok(Self {
            host: host.clone(),
            target: ProgressTarget::InlineCard {
                session_id,
                back_buttons,
            },
            state: Arc::new(Mutex::new(init_state)),
        })
    }

    pub fn is_active(&self) -> bool {
        !matches!(self.target, ProgressTarget::Noop)
    }

    /// Mark the previous active step as completed and display a new active step immediately.
    pub async fn step(&self, label: impl Into<String>) {
        let next = label.into();
        {
            let mut st = self.state.lock().await;
            st.builder_stage = BuilderStageKind::None;
            st.advance_step(next);
        }
        let _ = self.flush(true).await;
    }

    /// Update detail line under the current active step (debounced unless `force` is true).
    pub async fn set_detail(&self, detail: impl Into<String>, force: bool) {
        {
            let mut st = self.state.lock().await;
            st.detail = Some(detail.into());
        }
        let _ = self.flush(force).await;
    }

    /// Handle a `rust_builder` progress event, flushing major stage transitions at once
    /// and throttling rapid per-crate compile lines.
    pub async fn on_build_progress(&self, ev: BuildProgress) {
        if matches!(self.target, ProgressTarget::Noop) {
            return;
        }
        let kind = BuilderStageKind::from_progress(&ev);
        let force = {
            let mut st = self.state.lock().await;
            if kind != st.builder_stage {
                st.builder_stage = kind;
                let step_label = match kind {
                    BuilderStageKind::FetchingDeps => {
                        st.advance_step("Получаю зависимости (Cargo)…".into());
                        st.detail = Some(ev.message);
                        true
                    }
                    BuilderStageKind::Building => {
                        if let BuildStage::Building {
                            crate_name: Some(_),
                            ..
                        } = ev.stage
                        {
                            st.advance_step("Компилирую WASM-модуль (Cargo)…".into());
                            st.detail = Some(ev.message);
                        } else {
                            st.advance_step(ev.message);
                        }
                        true
                    }
                    _ => {
                        st.advance_step(ev.message);
                        true
                    }
                };
                step_label
            } else {
                st.detail = Some(ev.message);
                false
            }
        };
        let _ = self.flush(force).await;
    }

    /// Forward `rust_builder::ProgressSender` events live into this tracker while running `f`,
    /// guaranteeing the forwarder finishes draining before `track_build` returns.
    pub async fn track_build<F, Fut, T>(&self, f: F) -> Result<T>
    where
        F: FnOnce(Option<ProgressSender>) -> Fut,
        Fut: Future<Output = Result<T>>,
    {
        if matches!(self.target, ProgressTarget::Noop) {
            return f(None).await;
        }
        let (tx, mut rx) = mpsc::unbounded_channel::<BuildProgress>();
        let tracker = self.clone();
        let forwarder = tokio::spawn(async move {
            while let Some(ev) = rx.recv().await {
                tracker.on_build_progress(ev).await;
            }
        });
        let res = f(Some(tx)).await;
        let _ = forwarder.await;
        res
    }

    /// Complete the tracker with a ✅ summary message + completed stage history (Chat mode).
    pub async fn finish_success(
        &self,
        headline: impl Into<String>,
        details: Vec<(String, String, bool)>,
    ) -> Result<()> {
        {
            let mut st = self.state.lock().await;
            if let Some(active) = st.active_step.take() {
                st.push_completed(active);
            }
            st.detail = None;
            st.success_headline = Some(headline.into());
            st.success_details = details;
        }
        self.flush(true).await
    }

    /// Record failure on the active step and render the ❌ diagnostic card/message.
    pub async fn finish_error(&self, err: &CoreError) -> Result<()> {
        if matches!(self.target, ProgressTarget::Noop) {
            return Ok(());
        }
        {
            let mut st = self.state.lock().await;
            let failed = st
                .active_step
                .take()
                .unwrap_or_else(|| "Установка прервана".into());
            st.failed_step = Some(failed);
            st.failed_error = Some(err.to_string());
        }
        self.flush(true).await
    }

    async fn flush(&self, force: bool) -> Result<()> {
        match &self.target {
            ProgressTarget::Noop => Ok(()),
            ProgressTarget::Chat {
                chat_id,
                message_id,
            } => {
                let maybe_payload = {
                    let mut st = self.state.lock().await;
                    if !force
                        && st
                            .last_edit
                            .is_some_and(|t| t.elapsed() < BUILD_DETAIL_EDIT_INTERVAL)
                    {
                        return Ok(());
                    }
                    let (snap, rich) = st.render_chat_rich();
                    if snap == st.last_snapshot {
                        return Ok(());
                    }
                    st.last_snapshot = snap;
                    st.last_edit = Some(Instant::now());
                    Some(rich)
                };
                if let Some(rich) = maybe_payload {
                    self.host
                        .telegram_edit(*chat_id, *message_id, &rich, Default::default())
                        .await?;
                }
                Ok(())
            }
            ProgressTarget::InlineCard {
                session_id,
                back_buttons,
            } => {
                let maybe_view = {
                    let mut st = self.state.lock().await;
                    if !force
                        && st
                            .last_edit
                            .is_some_and(|t| t.elapsed() < BUILD_DETAIL_EDIT_INTERVAL)
                    {
                        return Ok(());
                    }
                    let (snap, view) = st.render_inline_view(back_buttons);
                    if snap == st.last_snapshot {
                        return Ok(());
                    }
                    st.last_snapshot = snap;
                    st.last_edit = Some(Instant::now());
                    Some(view)
                };
                if let Some(view) = maybe_view {
                    self.host.ui_edit_view(session_id, view).await?;
                }
                Ok(())
            }
        }
    }
}
