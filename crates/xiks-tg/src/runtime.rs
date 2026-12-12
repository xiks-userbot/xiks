use crate::convert::to_xiks_message;
use crate::gateway::GrammersGateway;
use crate::session::RusqliteSession;
use grammers_client::sender::UpdatesConfiguration;
use grammers_client::{Client, SignInError, update::Update};
use grammers_mtsender::SenderPool;
use grammers_tl_types as tl;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use xiks_core::{CoreError, Dispatcher, Result};
use xiks_types::{CallbackEvent, InlineQueryEvent};

#[derive(Debug, Clone)]
pub struct TelegramConfig {
    pub api_id: i32,
    pub api_hash: String,
    pub user_session_path: PathBuf,
    pub bot_session_path: Option<PathBuf>,
    pub bot_token: Option<String>,
    pub catch_up: bool,
}

#[async_trait::async_trait]
pub trait AuthPrompt: Send + Sync {
    async fn prompt_phone(&self) -> Result<String>;
    async fn prompt_code(&self) -> Result<String>;
    async fn prompt_password(&self, hint: Option<&str>) -> Result<String>;

    async fn on_status(&self, _message: &str) {}
    async fn on_warn(&self, _message: &str) {}
    async fn on_success(&self, _message: &str) {}
}

pub struct ConnectedTelegram {
    pub gateway: Arc<GrammersGateway>,
    pub owner_id: i64,
    pub bot_username: Option<String>,
    user_client: Client,
    user_updates_rx: mpsc::Receiver<grammers_session::updates::UpdatesLike>,
    bot_client: Option<Client>,
    bot_updates_rx: Option<mpsc::Receiver<grammers_session::updates::UpdatesLike>>,
    catch_up: bool,
    _pool_tasks: Vec<JoinHandle<()>>,
}

impl ConnectedTelegram {
    pub async fn connect(cfg: &TelegramConfig, auth_prompt: &dyn AuthPrompt) -> Result<Self> {
        if let Some(parent) = cfg.user_session_path.parent()
            && !parent.as_os_str().is_empty()
        {
            let _ = std::fs::create_dir_all(parent);
        }

        let user_session = Arc::new(
            RusqliteSession::open(&cfg.user_session_path)
                .map_err(|e| CoreError::Telegram(format!("user session open failed: {e}")))?,
        );
        let user_pool = SenderPool::new(Arc::clone(&user_session), cfg.api_id);
        let user_client = Client::new(user_pool.handle);
        let user_pool_task = tokio::spawn(user_pool.runner.run());

        if !user_client
            .is_authorized()
            .await
            .map_err(|e| CoreError::Telegram(e.to_string()))?
        {
            sign_in_user(&user_client, &cfg.api_hash, auth_prompt).await?;
        }

        let me = user_client
            .get_me()
            .await
            .map_err(|e| CoreError::Telegram(e.to_string()))?;
        let owner_id = me.id().bot_api_dialog_id().unwrap_or(0);

        // Warm peer cache so update gap resolution and incoming peer replies have access_hash cached.
        let mut initial_peer_refs = Vec::new();
        let mut dialogs = user_client.iter_dialogs();
        let mut warmed = 0usize;
        while warmed < 200 {
            match dialogs.next().await {
                Ok(Some(dialog)) => {
                    warmed += 1;
                    let pref = dialog.peer_ref();
                    if let Some(did) = pref.id.bot_api_dialog_id() {
                        initial_peer_refs.push((did, pref));
                    }
                }
                Ok(None) | Err(_) => break,
            }
        }

        let mut pool_tasks = vec![user_pool_task];
        let mut bot_client = None;
        let mut bot_updates_rx = None;
        let mut bot_username = None;

        if let Some(token) = cfg.bot_token.as_deref().filter(|t| !t.trim().is_empty()) {
            let bot_path = cfg
                .bot_session_path
                .clone()
                .unwrap_or_else(|| cfg.user_session_path.with_file_name("xiks_bot.session"));
            let bot_session = Arc::new(
                RusqliteSession::open(&bot_path)
                    .map_err(|e| CoreError::Telegram(format!("bot session open failed: {e}")))?,
            );
            let bot_pool = SenderPool::new(Arc::clone(&bot_session), cfg.api_id);
            let client = Client::new(bot_pool.handle);
            let bot_pool_task = tokio::spawn(bot_pool.runner.run());
            pool_tasks.push(bot_pool_task);

            if !client
                .is_authorized()
                .await
                .map_err(|e| CoreError::Telegram(e.to_string()))?
            {
                client
                    .bot_sign_in(token.trim(), &cfg.api_hash)
                    .await
                    .map_err(|e| CoreError::Telegram(format!("bot_sign_in failed: {e}")))?;
            }

            let bot_me = client
                .get_me()
                .await
                .map_err(|e| CoreError::Telegram(e.to_string()))?;
            bot_username = bot_me.username().map(str::to_string);
            bot_client = Some(client);
            bot_updates_rx = Some(bot_pool.updates);
        }

        let gateway = Arc::new(GrammersGateway::new(
            user_client.clone(),
            user_session,
            bot_client.clone(),
            owner_id,
        ));
        for (did, pref) in initial_peer_refs {
            gateway.cache_peer_ref(did, pref);
        }

        Ok(Self {
            gateway,
            owner_id,
            bot_username,
            user_client,
            user_updates_rx: user_pool.updates,
            bot_client,
            bot_updates_rx,
            catch_up: cfg.catch_up,
            _pool_tasks: pool_tasks,
        })
    }

    /// Run user and companion bot update streams until Ctrl+C / shutdown signal.
    pub async fn run_until_shutdown(self, dispatcher: Arc<Dispatcher>) -> Result<()> {
        let mut user_stream = self
            .user_client
            .stream_updates(
                self.user_updates_rx,
                UpdatesConfiguration {
                    catch_up: self.catch_up,
                    ..Default::default()
                },
            )
            .await
            .map_err(|e| CoreError::Telegram(e.to_string()))?;

        let disp_user = Arc::clone(&dispatcher);
        let gw_user = Arc::clone(&self.gateway);
        let user_task = tokio::spawn(async move {
            loop {
                match user_stream.next().await {
                    Ok(Update::NewMessage(msg)) | Ok(Update::MessageEdited(msg)) => {
                        gw_user.remember_message_peers(&msg).await;
                        let incoming = to_xiks_message(&msg, gw_user.owner_id());
                        let disp = Arc::clone(&disp_user);
                        tokio::spawn(async move {
                            if let Err(err) = disp.dispatch_message(incoming).await {
                                tracing::warn!(error = %err, "message dispatch failed");
                            }
                        });
                    }
                    Ok(_) => {}
                    Err(err) => {
                        tracing::error!(error = %err, "user update stream terminated");
                        break;
                    }
                }
            }
            let _ = user_stream.sync_update_state().await;
        });

        let bot_task = if let (Some(bot_client), Some(bot_rx)) =
            (self.bot_client, self.bot_updates_rx)
        {
            let mut bot_stream = bot_client
                .stream_updates(
                    bot_rx,
                    UpdatesConfiguration {
                        catch_up: false,
                        ..Default::default()
                    },
                )
                .await
                .map_err(|e| CoreError::Telegram(e.to_string()))?;
            let gw = Arc::clone(&self.gateway);
            let disp_bot = Arc::clone(&dispatcher);
            Some(tokio::spawn(async move {
                loop {
                    match bot_stream.next().await {
                        Ok(Update::InlineQuery(iq)) => {
                            let event = InlineQueryEvent {
                                query_id: iq.query_id(),
                                user_id: iq.sender_id().bot_api_dialog_id().unwrap_or(0),
                                query: iq.text().to_string(),
                                offset: iq.offset().to_string(),
                                chat_type: iq.peer_type().map(|p| format!("{p:?}")),
                            };
                            gw.track_inline_query(iq);
                            let disp = Arc::clone(&disp_bot);
                            tokio::spawn(async move {
                                if let Err(err) = disp.dispatch_inline_query(event).await {
                                    tracing::warn!(error = %err, "inline query dispatch failed");
                                }
                            });
                        }
                        Ok(Update::InlineSend(inline_send)) => {
                            if let Some(session_id) =
                                inline_send.text().strip_prefix("xiks_ui:").map(str::trim)
                                && let Some(msg_id) = inline_send.message_id()
                            {
                                let key = gw.track_inline_message_id(msg_id);
                                disp_bot.ui().bind_inline_message_id(session_id, key);
                            }
                        }
                        Ok(Update::CallbackQuery(cb)) => {
                            let callback_id = gw.track_callback(cb.clone());
                            let data = String::from_utf8_lossy(cb.data()).to_string();
                            let user_id = cb.sender_id().bot_api_dialog_id().unwrap_or(0);
                            let (chat_id, message_id, is_inline, inline_message_id) = match &cb.raw
                            {
                                tl::enums::Update::BotCallbackQuery(u) => (
                                    Some(cb.peer_id().bot_api_dialog_id().unwrap_or(0)),
                                    Some(u.msg_id),
                                    false,
                                    None,
                                ),
                                tl::enums::Update::InlineBotCallbackQuery(u) => (
                                    None,
                                    None,
                                    true,
                                    Some(gw.track_inline_message_id(u.msg_id.clone())),
                                ),
                                _ => (None, None, false, None),
                            };
                            let event = CallbackEvent {
                                session_id: String::new(),
                                callback_id,
                                payload: data,
                                user_id,
                                chat_id,
                                message_id,
                                is_inline,
                                inline_message_id,
                            };
                            let disp = Arc::clone(&disp_bot);
                            tokio::spawn(async move {
                                if let Err(err) = disp.dispatch_callback(event).await {
                                    tracing::warn!(error = %err, "callback dispatch failed");
                                }
                            });
                        }
                        Ok(_) => {}
                        Err(err) => {
                            tracing::error!(error = %err, "bot update stream terminated");
                            break;
                        }
                    }
                }
                let _ = bot_stream.sync_update_state().await;
            }))
        } else {
            None
        };

        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                tracing::info!("shutdown signal received");
            }
            _ = user_task => {}
        }
        if let Some(bt) = bot_task {
            bt.abort();
        }
        Ok(())
    }
}

async fn sign_in_user(client: &Client, api_hash: &str, prompt: &dyn AuthPrompt) -> Result<()> {
    let phone = prompt.prompt_phone().await?;
    prompt
        .on_status("Отправка кода подтверждения в Telegram...")
        .await;
    let token = client
        .request_login_code(phone.trim(), api_hash)
        .await
        .map_err(|e| CoreError::Telegram(format!("request_login_code failed: {e}")))?;
    prompt.on_success("Код подтверждения отправлен").await;

    loop {
        let code = prompt.prompt_code().await?;
        prompt.on_status("Проверка кода входа...").await;
        match client.sign_in(&token, code.trim()).await {
            Ok(_) => {
                prompt.on_success("Вход выполнен успешно").await;
                return Ok(());
            }
            Err(SignInError::InvalidCode) => {
                prompt
                    .on_warn("Неверный код входа. Попробуйте снова.")
                    .await;
                continue;
            }
            Err(SignInError::PasswordRequired(pw_token)) => {
                prompt
                    .on_status("Аккаунт защищён облачным паролем (2FA)")
                    .await;
                let hint = pw_token.hint().map(str::to_string);
                let mut current_pw_token = pw_token;
                loop {
                    let password = prompt.prompt_password(hint.as_deref()).await?;
                    prompt.on_status("Проверка облачного пароля (SRP)...").await;
                    match client
                        .check_password(current_pw_token, password.as_bytes())
                        .await
                    {
                        Ok(_) => {
                            prompt
                                .on_success("2FA проверка пройдена, вход выполнен")
                                .await;
                            return Ok(());
                        }
                        Err(SignInError::InvalidPassword(next_tok)) => {
                            prompt
                                .on_warn("Неверный облачный пароль. Попробуйте снова.")
                                .await;
                            current_pw_token = next_tok;
                        }
                        Err(err) => {
                            return Err(CoreError::Telegram(format!("2FA sign in failed: {err}")));
                        }
                    }
                }
            }
            Err(err) => {
                return Err(CoreError::Telegram(format!("sign in failed: {err}")));
            }
        }
    }
}
