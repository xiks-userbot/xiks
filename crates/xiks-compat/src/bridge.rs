use crate::hikka::hikka_form_to_ui_view;
use crate::protocol::{HostCallKind, HostToWorker, WorkerToHost};
use async_trait::async_trait;
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::sync::{Mutex, Notify, mpsc, oneshot};
use xiks_core::{CoreError, HostBridge, ModuleDriver, Result};
use xiks_types::{
    CallbackEvent, CommandInvocation, ConfigValue, IncomingMessage, InlineQueryEvent,
    ModuleManifest, parse_telegram_html,
};

#[async_trait]
pub trait BridgeTransport: Send + Sync {
    async fn send(&self, msg: HostToWorker) -> Result<()>;
    async fn recv(&self) -> Option<WorkerToHost>;
    async fn shutdown(&self) -> Result<()> {
        Ok(())
    }
}

/// Out-of-process RPC adapter implementing `ModuleDriver` for external runtimes (e.g. Python Hikka worker).
pub struct BridgeDriver {
    manifest: ModuleManifest,
    transport: Arc<dyn BridgeTransport>,
    host_slot: Arc<Mutex<Option<HostBridge>>>,
    pending_acks: Arc<Mutex<VecDeque<oneshot::Sender<Result<()>>>>>,
    call_lock: Mutex<()>,
    next_call_id: AtomicU64,
    stop: Arc<Notify>,
}

impl Drop for BridgeDriver {
    fn drop(&mut self) {
        self.stop.notify_waiters();
    }
}

impl BridgeDriver {
    pub fn new(manifest: ModuleManifest, transport: Arc<dyn BridgeTransport>) -> Arc<Self> {
        let stop = Arc::new(Notify::new());
        let driver = Arc::new(Self {
            manifest,
            transport: Arc::clone(&transport),
            host_slot: Arc::new(Mutex::new(None)),
            pending_acks: Arc::new(Mutex::new(VecDeque::new())),
            call_lock: Mutex::new(()),
            next_call_id: AtomicU64::new(1),
            stop: Arc::clone(&stop),
        });
        Self::spawn_pump(Arc::downgrade(&driver), transport, stop);
        driver
    }

    fn spawn_pump(
        driver: std::sync::Weak<Self>,
        transport: Arc<dyn BridgeTransport>,
        stop: Arc<Notify>,
    ) {
        tokio::spawn(async move {
            loop {
                let msg = tokio::select! {
                    _ = stop.notified() => break,
                    maybe = transport.recv() => match maybe {
                        Some(msg) => msg,
                        None => break,
                    }
                };
                let Some(driver) = driver.upgrade() else {
                    break;
                };
                match msg {
                    WorkerToHost::EventAck { ok, error, .. } => {
                        let waiter = driver.pending_acks.lock().await.pop_front();
                        if let Some(tx) = waiter {
                            let res = if ok {
                                Ok(())
                            } else {
                                Err(CoreError::Plugin {
                                    module_id: driver.manifest.id.clone(),
                                    message: error.unwrap_or_else(|| "bridge call failed".into()),
                                })
                            };
                            let _ = tx.send(res);
                        }
                    }
                    WorkerToHost::HostCall {
                        call_id,
                        module_id: _,
                        call,
                    } => {
                        let host_opt = driver.host_slot.lock().await.clone();
                        let transport_ref = Arc::clone(&transport);
                        let module_id = driver.manifest.id.clone();
                        tokio::spawn(async move {
                            let reply = match host_opt {
                                Some(host) => execute_host_call(&host, call).await,
                                None => Err(CoreError::Plugin {
                                    module_id,
                                    message: "host bridge unavailable".into(),
                                }),
                            };
                            let envelope = match reply {
                                Ok(payload) => HostToWorker::HostReply {
                                    call_id,
                                    ok: true,
                                    payload,
                                },
                                Err(err) => HostToWorker::HostReply {
                                    call_id,
                                    ok: false,
                                    payload: serde_json::Value::String(err.to_string()),
                                },
                            };
                            let _ = transport_ref.send(envelope).await;
                        });
                    }
                    WorkerToHost::ModuleLoaded { .. } | WorkerToHost::HikkaModuleLoaded { .. } => {}
                }
            }
            // Fail any inflight waiters cleanly if worker process exits.
            if let Some(driver) = driver.upgrade() {
                let mut waiters = driver.pending_acks.lock().await;
                while let Some(tx) = waiters.pop_front() {
                    let _ = tx.send(Err(CoreError::Plugin {
                        module_id: driver.manifest.id.clone(),
                        message: "compat worker closed channel".into(),
                    }));
                }
            }
        });
    }

    async fn call_worker(&self, host: &HostBridge, msg: HostToWorker) -> Result<()> {
        let _guard = self.call_lock.lock().await;
        let previous_host = {
            let mut slot = self.host_slot.lock().await;
            let prev = slot.clone();
            *slot = Some(host.clone());
            prev
        };
        let (tx, rx) = oneshot::channel();
        self.pending_acks.lock().await.push_back(tx);
        let _ = self.next_call_id.fetch_add(1, Ordering::Relaxed);
        if let Err(err) = self.transport.send(msg).await {
            let _ = self.pending_acks.lock().await.pop_back();
            *self.host_slot.lock().await = previous_host;
            return Err(err);
        }
        let res = tokio::time::timeout(std::time::Duration::from_secs(30), rx)
            .await
            .map_err(|_| CoreError::Plugin {
                module_id: self.manifest.id.clone(),
                message: "compat worker timed out waiting for event_ack".into(),
            })?
            .map_err(|_| CoreError::Plugin {
                module_id: self.manifest.id.clone(),
                message: "compat worker closed channel".into(),
            })?;
        // Keep base host available for callbacks/ticks without holding stale per-command IoCapture.
        if host.io_capture().is_some() {
            *self.host_slot.lock().await = previous_host;
        }
        res
    }
}

async fn execute_host_call(host: &HostBridge, call: HostCallKind) -> Result<serde_json::Value> {
    match call {
        HostCallKind::Log { level, message } => {
            tracing::info!(module = %host.module_id(), level = %level, "{message}");
            Ok(serde_json::Value::Null)
        }
        HostCallKind::IoWrite { text, parse_html } => {
            let rich = if parse_html {
                parse_telegram_html(&text)
            } else {
                xiks_types::RichText::plain(text)
            };
            host.write_stdout(rich);
            Ok(serde_json::Value::Null)
        }
        HostCallKind::StorageGet { key } => {
            let val = host.storage_get_raw(&key)?;
            Ok(serde_json::to_value(val)?)
        }
        HostCallKind::StorageSet { key, value_json } => {
            host.storage_set_raw(&key, &value_json)?;
            Ok(serde_json::Value::Null)
        }
        HostCallKind::StorageDelete { key } => {
            Ok(serde_json::Value::Bool(host.storage_delete(&key)?))
        }
        HostCallKind::StorageKeys { prefix } => {
            Ok(serde_json::to_value(host.storage_keys(prefix.as_deref())?)?)
        }
        HostCallKind::ConfigGet { key } => Ok(serde_json::to_value(host.config_get(&key)?)?),
        HostCallKind::CoreInfo => Ok(serde_json::to_value(host.core_info())?),
        HostCallKind::TelegramSend {
            chat_id,
            html,
            opts,
        } => {
            let rich = if opts.parse_html {
                parse_telegram_html(&html)
            } else {
                xiks_types::RichText::plain(html)
            };
            let sent = host.telegram_send(chat_id, &rich, opts).await?;
            Ok(serde_json::to_value(sent)?)
        }
        HostCallKind::TelegramEdit {
            chat_id,
            message_id,
            html,
            opts,
        } => {
            let rich = if opts.parse_html {
                parse_telegram_html(&html)
            } else {
                xiks_types::RichText::plain(html)
            };
            host.telegram_edit(chat_id, message_id, &rich, opts).await?;
            Ok(serde_json::Value::Null)
        }
        HostCallKind::TelegramDelete {
            chat_id,
            message_ids,
            revoke,
        } => {
            host.telegram_delete(chat_id, &message_ids, revoke).await?;
            Ok(serde_json::Value::Null)
        }
        HostCallKind::TelegramAnswer {
            message,
            html,
            opts,
        } => {
            let rich = if opts.parse_html {
                parse_telegram_html(&html)
            } else {
                xiks_types::RichText::plain(html)
            };
            let sent = host.telegram_answer(&message, &rich, opts).await?;
            Ok(serde_json::to_value(sent)?)
        }
        HostCallKind::TelegramGetMessages {
            chat_id,
            message_ids,
        } => {
            let msgs = host.telegram_get_messages(chat_id, &message_ids).await?;
            Ok(serde_json::to_value(msgs)?)
        }
        HostCallKind::TelegramGetHistory {
            chat_id,
            limit,
            offset_id,
        } => {
            let msgs = host.telegram_get_history(chat_id, limit, offset_id).await?;
            Ok(serde_json::to_value(msgs)?)
        }
        HostCallKind::TelegramPeerInfo { peer_id } => {
            let peer = host.telegram_peer_info(peer_id).await?;
            Ok(serde_json::to_value(peer)?)
        }
        HostCallKind::TelegramResolveUsername { username } => {
            let peer = host.telegram_resolve_username(&username).await?;
            Ok(serde_json::to_value(peer)?)
        }
        HostCallKind::UiSendView {
            chat_id,
            reply_to,
            edit_outgoing_msg_id,
            view,
        } => {
            let sid = host
                .ui_send_view(
                    host.core_info().owner_id,
                    chat_id,
                    reply_to,
                    edit_outgoing_msg_id,
                    view,
                )
                .await?;
            Ok(serde_json::Value::String(sid))
        }
        HostCallKind::UiEditView { session_id, view } => {
            host.ui_edit_view(&session_id, view).await?;
            Ok(serde_json::Value::Null)
        }
        HostCallKind::UiAnswerCallback {
            callback_id,
            text,
            alert,
        } => {
            host.ui_answer_callback(&callback_id, text.as_deref(), alert)
                .await?;
            Ok(serde_json::Value::Null)
        }
        HostCallKind::UiAnswerInline {
            query_id,
            results,
            cache_time,
            is_personal,
        } => {
            host.ui_answer_inline(
                host.core_info().owner_id,
                query_id,
                &results,
                cache_time,
                is_personal,
            )
            .await?;
            Ok(serde_json::Value::Null)
        }
        HostCallKind::HikkaSendForm {
            title,
            html_text,
            markup,
            chat_id,
            reply_to,
            edit_outgoing_msg_id,
        } => {
            let view = hikka_form_to_ui_view(title, &html_text, &markup);
            let sid = host
                .ui_send_view(
                    host.core_info().owner_id,
                    chat_id,
                    reply_to,
                    edit_outgoing_msg_id,
                    view,
                )
                .await?;
            Ok(serde_json::Value::String(sid))
        }
        HostCallKind::HikkaEditForm {
            session_id,
            title,
            html_text,
            markup,
        } => {
            let view = hikka_form_to_ui_view(title, &html_text, &markup);
            host.ui_edit_view(&session_id, view).await?;
            Ok(serde_json::Value::Null)
        }
    }
}

#[async_trait]
impl ModuleDriver for BridgeDriver {
    fn manifest(&self) -> &ModuleManifest {
        &self.manifest
    }

    async fn on_load(&self, host: &HostBridge) -> Result<()> {
        self.call_worker(
            host,
            HostToWorker::OnLoad {
                module_id: self.manifest.id.clone(),
            },
        )
        .await
    }

    async fn on_unload(&self, host: &HostBridge) -> Result<()> {
        let res = self
            .call_worker(
                host,
                HostToWorker::OnUnload {
                    module_id: self.manifest.id.clone(),
                },
            )
            .await;
        let _ = self.transport.send(HostToWorker::Shutdown).await;
        let _ = self.transport.shutdown().await;
        res
    }

    async fn on_config_changed(
        &self,
        host: &HostBridge,
        key: &str,
        value: &ConfigValue,
    ) -> Result<()> {
        self.call_worker(
            host,
            HostToWorker::OnConfigChanged {
                module_id: self.manifest.id.clone(),
                key: key.to_string(),
                value: value.clone(),
            },
        )
        .await
    }

    async fn on_command(&self, host: &HostBridge, inv: &CommandInvocation) -> Result<()> {
        self.call_worker(
            host,
            HostToWorker::OnCommand {
                module_id: self.manifest.id.clone(),
                invocation: inv.clone(),
            },
        )
        .await
    }

    async fn on_watcher(&self, host: &HostBridge, msg: &IncomingMessage) -> Result<()> {
        self.call_worker(
            host,
            HostToWorker::OnWatcher {
                module_id: self.manifest.id.clone(),
                message: msg.clone(),
            },
        )
        .await
    }

    async fn on_callback(&self, host: &HostBridge, cb: &CallbackEvent) -> Result<()> {
        self.call_worker(
            host,
            HostToWorker::OnCallback {
                module_id: self.manifest.id.clone(),
                event: cb.clone(),
            },
        )
        .await
    }

    async fn on_inline_query(&self, host: &HostBridge, iq: &InlineQueryEvent) -> Result<()> {
        self.call_worker(
            host,
            HostToWorker::OnInlineQuery {
                module_id: self.manifest.id.clone(),
                event: iq.clone(),
            },
        )
        .await
    }

    async fn on_tick(&self, host: &HostBridge, loop_name: &str) -> Result<()> {
        self.call_worker(
            host,
            HostToWorker::OnTick {
                module_id: self.manifest.id.clone(),
                loop_name: loop_name.to_string(),
            },
        )
        .await
    }
}

/// In-memory duplex transport useful for testing compatibility workers without spawning subprocesses.
pub struct InMemoryBridgeTransport {
    to_worker: mpsc::UnboundedSender<HostToWorker>,
    from_worker: Mutex<mpsc::UnboundedReceiver<WorkerToHost>>,
}

pub struct WorkerSideHandle {
    pub from_host: mpsc::UnboundedReceiver<HostToWorker>,
    pub to_host: mpsc::UnboundedSender<WorkerToHost>,
}

impl InMemoryBridgeTransport {
    pub fn pair() -> (Arc<Self>, WorkerSideHandle) {
        let (h2w_tx, h2w_rx) = mpsc::unbounded_channel();
        let (w2h_tx, w2h_rx) = mpsc::unbounded_channel();
        (
            Arc::new(Self {
                to_worker: h2w_tx,
                from_worker: Mutex::new(w2h_rx),
            }),
            WorkerSideHandle {
                from_host: h2w_rx,
                to_host: w2h_tx,
            },
        )
    }
}

#[async_trait]
impl BridgeTransport for InMemoryBridgeTransport {
    async fn send(&self, msg: HostToWorker) -> Result<()> {
        self.to_worker.send(msg).map_err(|_| CoreError::Plugin {
            module_id: "compat-bridge".into(),
            message: "worker receiver dropped".into(),
        })
    }

    async fn recv(&self) -> Option<WorkerToHost> {
        self.from_worker.lock().await.recv().await
    }
}

// Re-export HashMap anchor if future multi-module worker multiplexers need it.
#[allow(dead_code)]
type _MultiplexMap = HashMap<String, String>;
