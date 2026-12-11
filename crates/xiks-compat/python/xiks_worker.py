#!/usr/bin/env python3
"""
Xiks out-of-process Python compatibility worker for Hikka, FTG, GeekTG,
Heroku, Telethon-generic, and Dragon/Pyrogram modules.

Communicates over line-delimited JSON-RPC (stdin/stdout) with `BridgeDriver`.
"""

from __future__ import annotations

import asyncio
import html as html_lib
import importlib
import importlib.util
import inspect
import json
import os
import platform
import random
import re
import sys
import threading
import time
import traceback
import types
from pathlib import Path
from typing import Any, Callable, Dict, List, Optional, Tuple

_WORKER_START_TIME = time.monotonic()


# Preserve protocol stdout stream and redirect user prints to stderr so arbitrary
# `print()` statements in third-party plugins never corrupt NDJSON framing.
if hasattr(sys.stdin, "reconfigure"):
    sys.stdin.reconfigure(encoding="utf-8", errors="replace")
if hasattr(sys.stdout, "reconfigure"):
    sys.stdout.reconfigure(encoding="utf-8", errors="replace")

_PROTO_OUT = sys.stdout
sys.stdout = sys.stderr
_WRITE_LOCK = threading.Lock()


def _send_proto(obj: Dict[str, Any]) -> None:
    line = json.dumps(obj, ensure_ascii=False)
    with _WRITE_LOCK:
        _PROTO_OUT.write(line + "\n")
        _PROTO_OUT.flush()


class WorkerBridge:
    def __init__(self, loop: asyncio.AbstractEventLoop) -> None:
        self.loop = loop
        self.module_id: str = "compat.unknown"
        self.core_info: Dict[str, Any] = {"language": "ru", "prefixes": ["."], "owner_id": 0}
        self._next_call_id = 1
        self._pending_replies: Dict[int, asyncio.Future[Any]] = {}
        self._flush_tasks: List[asyncio.Task[Any]] = []

    def track_task(self, coro: Any) -> asyncio.Task[Any]:
        task = self.loop.create_task(coro)
        self._flush_tasks.append(task)
        return task

    async def flush_background(self) -> None:
        if not self._flush_tasks:
            return
        tasks = list(self._flush_tasks)
        self._flush_tasks.clear()
        await asyncio.gather(*tasks, return_exceptions=True)

    async def call_host(self, op: str, **params: Any) -> Any:
        cid = self._next_call_id
        self._next_call_id += 1
        fut: asyncio.Future[Any] = self.loop.create_future()
        self._pending_replies[cid] = fut
        _send_proto(
            {
                "type": "host_call",
                "call_id": cid,
                "module_id": self.module_id,
                "call": {"op": op, **params},
            }
        )
        return await fut

    def resolve_reply(self, call_id: int, ok: bool, payload: Any) -> None:
        fut = self._pending_replies.pop(call_id, None)
        if fut is not None and not fut.done():
            if ok:
                fut.set_result(payload)
            else:
                fut.set_exception(RuntimeError(str(payload)))


# ---------------------------------------------------------------------------
# Telegram Object Proxies (Hikka / Telethon / Pyrogram compatible subset)
# ---------------------------------------------------------------------------


class PeerProxy:
    def __init__(self, data: Optional[Dict[str, Any]] = None, fallback_id: int = 0) -> None:
        data = data or {}
        self.id: int = int(data.get("id", fallback_id) or fallback_id)
        self.title: Optional[str] = data.get("title") or data.get("name")
        self.first_name: str = data.get("first_name") or (self.title or "")
        self.last_name: Optional[str] = data.get("last_name")
        self.username: Optional[str] = data.get("username")
        self.kind: str = str(data.get("kind", "unknown"))
        self.is_bot: bool = self.kind == "bot"
        self.bot: bool = self.is_bot
        self.premium: bool = False
        self.verified: bool = False
        self.deleted: bool = False
        self.scam: bool = False
        self.fake: bool = False


class MessageProxy:
    def __init__(
        self,
        bridge: WorkerBridge,
        msg: Dict[str, Any],
        inv: Optional[Dict[str, Any]] = None,
    ) -> None:
        self._bridge = bridge
        self._raw = msg
        self._inv = inv or {}
        self.id: int = int(msg.get("message_id", 0))
        self.message_id: int = self.id
        self.chat_id: int = int(msg.get("chat_id", 0))
        self.sender_id: Optional[int] = msg.get("sender_id")
        self.from_id: Optional[int] = self.sender_id
        self.peer_id: int = self.chat_id
        self.text: str = msg.get("text", "") or ""
        self.raw_text: str = self.text
        self.message: str = self.text
        self.caption: str = self.text
        self.out: bool = bool(msg.get("is_outgoing", False))
        self.is_outgoing: bool = self.out
        self.reply_to_msg_id: Optional[int] = msg.get("reply_to_msg_id")
        self.is_reply: bool = self.reply_to_msg_id is not None
        self.date: int = int(msg.get("timestamp", 0))
        self.file: Any = None
        self.media: Any = None
        self.photo: Any = None
        self.document: Any = None
        self.sticker: Any = None
        self.video: Any = None
        self.audio: Any = None
        self.voice: Any = None
        self.is_private: bool = msg.get("chat_kind") in ("private", "bot")
        self.is_group: bool = msg.get("chat_kind") in ("group", "supergroup")
        self.is_channel: bool = msg.get("chat_kind") == "channel"

        # Command / Shell pipeline attributes exposed cleanly to modules.
        self.args: List[str] = list(self._inv.get("args", []))
        self.raw_args: str = str(self._inv.get("raw_args", ""))
        self.flags: Dict[str, Optional[str]] = dict(self._inv.get("flags", {}))
        self.stdin: Optional[str] = self._inv.get("stdin")
        self.piped: bool = bool(self._inv.get("piped", False))
        self.simple: bool = bool(self._inv.get("simple", False))
        cmd_name = self._inv.get("command")
        self.command: List[str] = [cmd_name, *self.args] if cmd_name else []

        self.chat = PeerProxy(
            {"id": self.chat_id, "title": msg.get("chat_title"), "kind": msg.get("chat_kind")},
            fallback_id=self.chat_id,
        )
        self.sender = PeerProxy(
            {
                "id": self.sender_id or 0,
                "first_name": msg.get("sender_name") or "",
                "username": msg.get("sender_username"),
            },
            fallback_id=self.sender_id or 0,
        )
        self.from_user = self.sender

    async def edit(
        self,
        text: Any,
        parse_mode: Optional[str] = "html",
        link_preview: bool = False,
        disable_web_page_preview: bool = True,
        **_kwargs: Any,
    ) -> "MessageProxy":
        html_str = str(text)
        parse_html = parse_mode is None or str(parse_mode).lower() in ("html", "htm")
        if self._inv and self.out:
            await self._bridge.call_host(
                "telegram_answer",
                message=self._raw,
                html=html_str,
                opts={
                    "parse_html": parse_html,
                    "disable_preview": bool(disable_web_page_preview and not link_preview),
                },
            )
            return self
        await self._bridge.call_host(
            "telegram_edit",
            chat_id=self.chat_id,
            message_id=self.id,
            html=html_str,
            opts={
                "parse_html": parse_html,
                "disable_preview": bool(disable_web_page_preview and not link_preview),
            },
        )
        return self

    async def edit_text(self, text: Any, **kwargs: Any) -> "MessageProxy":
        return await self.edit(text, **kwargs)

    async def reply(
        self,
        text: Any,
        parse_mode: Optional[str] = "html",
        link_preview: bool = False,
        **_kwargs: Any,
    ) -> "MessageProxy":
        if self._inv and (not self.out or self._inv.get("piped")):
            res = await self._bridge.call_host(
                "telegram_answer",
                message=self._raw,
                html=str(text),
                opts={
                    "reply_to": self.id,
                    "parse_html": parse_mode is None or str(parse_mode).lower() in ("html", "htm"),
                    "disable_preview": not link_preview,
                },
            )
        else:
            res = await self._bridge.call_host(
                "telegram_send",
                chat_id=self.chat_id,
                html=str(text),
                opts={
                    "reply_to": self.id,
                    "parse_html": parse_mode is None or str(parse_mode).lower() in ("html", "htm"),
                    "disable_preview": not link_preview,
                },
            )
        return MessageProxy(
            self._bridge,
            {"chat_id": self.chat_id, "message_id": res.get("message_id", 0), "is_outgoing": True, "text": str(text)},
        )

    async def reply_text(self, text: Any, **kwargs: Any) -> "MessageProxy":
        return await self.reply(text, **kwargs)

    async def respond(
        self,
        text: Any,
        parse_mode: Optional[str] = "html",
        link_preview: bool = False,
        **_kwargs: Any,
    ) -> "MessageProxy":
        res = await self._bridge.call_host(
            "telegram_send",
            chat_id=self.chat_id,
            html=str(text),
            opts={
                "parse_html": parse_mode is None or str(parse_mode).lower() in ("html", "htm"),
                "disable_preview": not link_preview,
            },
        )
        return MessageProxy(
            self._bridge,
            {"chat_id": self.chat_id, "message_id": res.get("message_id", 0), "is_outgoing": True, "text": str(text)},
        )

    async def delete(self, revoke: bool = True) -> None:
        await self._bridge.call_host(
            "telegram_delete",
            chat_id=self.chat_id,
            message_ids=[self.id],
            revoke=revoke,
        )

    async def get_reply_message(self) -> Optional["MessageProxy"]:
        if self.reply_to_msg_id is None:
            return None
        msgs = await self._bridge.call_host(
            "telegram_get_messages",
            chat_id=self.chat_id,
            message_ids=[int(self.reply_to_msg_id)],
        )
        if msgs and msgs[0] is not None:
            return MessageProxy(self._bridge, msgs[0])
        return None

    async def get_sender(self) -> PeerProxy:
        if self.sender_id is None:
            return self.sender
        info = await self._bridge.call_host("telegram_peer_info", peer_id=int(self.sender_id))
        return PeerProxy(info, fallback_id=int(self.sender_id)) if info else self.sender

    async def get_chat(self) -> PeerProxy:
        info = await self._bridge.call_host("telegram_peer_info", peer_id=int(self.chat_id))
        return PeerProxy(info, fallback_id=int(self.chat_id)) if info else self.chat


class ClientProxy:
    def __init__(self, bridge: WorkerBridge) -> None:
        self._bridge = bridge
        self.session = types.SimpleNamespace(filename="xiks.session", dc_id=2)

    @property
    def tg_id(self) -> int:
        return int(self._bridge.core_info.get("owner_id", 0) or 0)

    @property
    def tl_id(self) -> int:
        return self.tg_id

    @property
    def hikka_me(self) -> PeerProxy:
        return PeerProxy({"id": self.tg_id, "first_name": "Owner"}, fallback_id=self.tg_id)

    def is_connected(self) -> bool:
        return True

    async def __call__(self, request: Any) -> Any:
        req_name = type(request).__name__
        raise NotImplementedError(
            f"Raw MTProto TL request '{req_name}' is not supported by xiks-compat MVP"
        )

    async def get_me(self) -> PeerProxy:
        owner = int(self._bridge.core_info.get("owner_id", 0))
        info = await self._bridge.call_host("telegram_peer_info", peer_id=owner) if owner else None
        return PeerProxy(info, fallback_id=owner)

    async def send_message(
        self,
        entity: Any,
        text: Any,
        reply_to: Optional[int] = None,
        parse_mode: Optional[str] = "html",
        link_preview: bool = False,
        **_kwargs: Any,
    ) -> MessageProxy:
        chat_id = await self._resolve_chat_id(entity)
        res = await self._bridge.call_host(
            "telegram_send",
            chat_id=chat_id,
            html=str(text),
            opts={
                "reply_to": reply_to,
                "parse_html": parse_mode is None or str(parse_mode).lower() in ("html", "htm"),
                "disable_preview": not link_preview,
            },
        )
        return MessageProxy(
            self._bridge,
            {"chat_id": chat_id, "message_id": res.get("message_id", 0), "is_outgoing": True, "text": str(text)},
        )

    async def edit_message(
        self,
        entity: Any,
        message_id: int,
        text: Any,
        parse_mode: Optional[str] = "html",
        link_preview: bool = False,
        **_kwargs: Any,
    ) -> None:
        chat_id = await self._resolve_chat_id(entity)
        await self._bridge.call_host(
            "telegram_edit",
            chat_id=chat_id,
            message_id=int(message_id),
            html=str(text),
            opts={
                "parse_html": parse_mode is None or str(parse_mode).lower() in ("html", "htm"),
                "disable_preview": not link_preview,
            },
        )

    async def delete_messages(self, entity: Any, message_ids: Any, revoke: bool = True) -> None:
        chat_id = await self._resolve_chat_id(entity)
        ids = [int(x) for x in (message_ids if isinstance(message_ids, (list, tuple)) else [message_ids])]
        await self._bridge.call_host("telegram_delete", chat_id=chat_id, message_ids=ids, revoke=revoke)

    async def get_messages(
        self,
        entity: Any,
        ids: Optional[Any] = None,
        limit: int = 10,
        offset_id: int = 0,
    ) -> Any:
        chat_id = await self._resolve_chat_id(entity)
        if ids is not None:
            single = isinstance(ids, int)
            id_list = [int(ids)] if single else [int(x) for x in ids]
            res = await self._bridge.call_host(
                "telegram_get_messages", chat_id=chat_id, message_ids=id_list
            )
            proxies = [MessageProxy(self._bridge, m) if m is not None else None for m in res]
            return proxies[0] if single else proxies
        rows = await self._bridge.call_host(
            "telegram_get_history", chat_id=chat_id, limit=int(limit), offset_id=int(offset_id)
        )
        return [MessageProxy(self._bridge, m) for m in rows]

    async def iter_messages(self, entity: Any, limit: int = 20, offset_id: int = 0, **_kwargs: Any):
        msgs = await self.get_messages(entity, limit=limit, offset_id=offset_id)
        for m in msgs:
            yield m

    async def get_entity(self, target: Any) -> PeerProxy:
        if isinstance(target, PeerProxy):
            return target
        if isinstance(target, int) or (isinstance(target, str) and target.lstrip("-").isdigit()):
            pid = int(target)
            info = await self._bridge.call_host("telegram_peer_info", peer_id=pid)
            return PeerProxy(info, fallback_id=pid)
        if isinstance(target, str):
            info = await self._bridge.call_host("telegram_resolve_username", username=target)
            if info:
                return PeerProxy(info)
            raise ValueError(f"Peer '{target}' not found")
        raise ValueError(f"Unsupported entity: {target!r}")

    async def _resolve_chat_id(self, entity: Any) -> int:
        if isinstance(entity, int):
            return entity
        if isinstance(entity, PeerProxy):
            return entity.id
        if isinstance(entity, str) and entity.lstrip("-").isdigit():
            return int(entity)
        peer = await self.get_entity(entity)
        return peer.id


# ---------------------------------------------------------------------------
# Synchronous-compatible Storage, Config, Localized Strings & Inline UI
# ---------------------------------------------------------------------------


class _DbPointer:
    def __init__(self, initial: Any, on_save: Callable[[Any], None]) -> None:
        self._value = initial
        self._on_save = on_save

    def save(self) -> None:
        self._on_save(self._value)

    def __getattr__(self, item: str) -> Any:
        return getattr(self._value, item)

    def __getitem__(self, item: Any) -> Any:
        return self._value[item]

    def __setitem__(self, key: Any, value: Any) -> None:
        self._value[key] = value
        self._on_save(self._value)

    def __len__(self) -> int:
        return len(self._value)

    def __iter__(self):
        return iter(self._value)


class DbProxy:
    def __init__(self, bridge: WorkerBridge) -> None:
        self._bridge = bridge
        self._cache: Dict[str, Any] = {}

    async def preload(self) -> None:
        keys = await self._bridge.call_host("storage_keys", prefix=None)
        for k in keys or []:
            raw = await self._bridge.call_host("storage_get", key=k)
            if raw is not None:
                try:
                    self._cache[k] = json.loads(raw)
                except Exception:
                    self._cache[k] = raw

    def _storage_key(self, owner: Optional[str], key: str) -> str:
        return f"{owner}:{key}" if owner else key

    def get(self, owner: Any, key: Optional[str] = None, default: Any = None) -> Any:
        if key is None:
            sk = str(owner)
        else:
            sk = self._storage_key(str(owner), str(key))
        return self._cache.get(sk, default)

    def set(self, owner: Any, key: Any, value: Any = None) -> None:
        if value is None and not isinstance(key, str):
            sk = str(owner)
            val = key
        else:
            sk = self._storage_key(str(owner), str(key))
            val = value
        self._cache[sk] = val
        raw = json.dumps(val, ensure_ascii=False)
        self._bridge.track_task(self._bridge.call_host("storage_set", key=sk, value_json=raw))

    def pointer(self, owner: str, key: str, default: Any = None) -> _DbPointer:
        current = self.get(owner, key, None)
        if current is None:
            current = default if default is not None else []
            self.set(owner, key, current)
        return _DbPointer(current, lambda v: self.set(owner, key, v))


class LocalizedStrings(dict):
    def __init__(self, strings: Optional[Dict[str, str]] = None, ru_strings: Optional[Dict[str, str]] = None, bridge: Optional[WorkerBridge] = None) -> None:
        super().__init__(strings or {})
        self._ru = dict(ru_strings or {})
        self._bridge = bridge

    def __call__(self, key: str, *_args: Any, **_kwargs: Any) -> str:
        lang = ""
        if self._bridge is not None:
            lang = str(self._bridge.core_info.get("language", "")).lower()
        if lang.startswith("ru") and key in self._ru:
            return self._ru[key]
        return str(super().get(key, key))


class _ValidatorBase:
    kind = "any"

    def to_dto(self) -> Dict[str, Any]:
        return {"kind": self.kind}


class _Validators:
    @staticmethod
    def String(length: Optional[int] = None, **_kwargs: Any) -> _ValidatorBase:
        class _V(_ValidatorBase):
            def to_dto(self) -> Dict[str, Any]:
                return {"kind": "string", "length": length}

        return _V()

    @staticmethod
    def Integer(minimum: Optional[int] = None, maximum: Optional[int] = None, **_kwargs: Any) -> _ValidatorBase:
        class _V(_ValidatorBase):
            def to_dto(self) -> Dict[str, Any]:
                return {"kind": "integer", "minimum": minimum, "maximum": maximum}

        return _V()

    @staticmethod
    def Float(minimum: Optional[float] = None, maximum: Optional[float] = None, **_kwargs: Any) -> _ValidatorBase:
        class _V(_ValidatorBase):
            def to_dto(self) -> Dict[str, Any]:
                return {"kind": "float", "minimum": minimum, "maximum": maximum}

        return _V()

    @staticmethod
    def Boolean(**_kwargs: Any) -> _ValidatorBase:
        class _V(_ValidatorBase):
            kind = "boolean"

        return _V()

    @staticmethod
    def Choice(possible_values: List[str], **_kwargs: Any) -> _ValidatorBase:
        class _V(_ValidatorBase):
            def to_dto(self) -> Dict[str, Any]:
                return {"kind": "choice", "options": [str(x) for x in possible_values]}

        return _V()

    @staticmethod
    def Series(validator: Optional[_ValidatorBase] = None, min_len: Optional[int] = None, max_len: Optional[int] = None, **_kwargs: Any) -> _ValidatorBase:
        class _V(_ValidatorBase):
            def to_dto(self) -> Dict[str, Any]:
                return {
                    "kind": "series",
                    "min_len": min_len,
                    "max_len": max_len,
                    "inner": validator.to_dto() if validator else None,
                }

        return _V()

    @staticmethod
    def Hidden(validator: Optional[_ValidatorBase] = None, **_kwargs: Any) -> _ValidatorBase:
        class _V(_ValidatorBase):
            def to_dto(self) -> Dict[str, Any]:
                return {"kind": "hidden", "inner": validator.to_dto() if validator else None}

        return _V()

    @staticmethod
    def RegExp(regex: str, **_kwargs: Any) -> _ValidatorBase:
        class _V(_ValidatorBase):
            def to_dto(self) -> Dict[str, Any]:
                return {"kind": "reg_exp", "regex": regex}

        return _V()

    @staticmethod
    def Link(**_kwargs: Any) -> _ValidatorBase:
        class _V(_ValidatorBase):
            kind = "link"

        return _V()

    @staticmethod
    def TelegramID(**_kwargs: Any) -> _ValidatorBase:
        class _V(_ValidatorBase):
            kind = "telegram_id"

        return _V()

    @staticmethod
    def Union(*validators: _ValidatorBase, **_kwargs: Any) -> _ValidatorBase:
        class _V(_ValidatorBase):
            def to_dto(self) -> Dict[str, Any]:
                return {"kind": "union", "validators": [v.to_dto() for v in validators]}

        return _V()


class ConfigValue:
    def __init__(
        self,
        option: str,
        default: Any = None,
        doc: Any = "",
        validator: Optional[_ValidatorBase] = None,
        on_change: Optional[Callable[..., Any]] = None,
        **_kwargs: Any,
    ) -> None:
        self.option = option
        self.default = default
        self.doc = doc
        self.validator = validator
        self.on_change = on_change


class ModuleConfig(dict):
    def __init__(self, *items: Any) -> None:
        super().__init__()
        self._specs: List[ConfigValue] = []
        idx = 0
        while idx < len(items):
            item = items[idx]
            if isinstance(item, ConfigValue):
                self._specs.append(item)
                super().__setitem__(item.option, item.default)
                idx += 1
            elif isinstance(item, str) and idx + 2 < len(items):
                cv = ConfigValue(item, items[idx + 1], items[idx + 2])
                self._specs.append(cv)
                super().__setitem__(cv.option, cv.default)
                idx += 3
            else:
                idx += 1

    def to_dto_list(self) -> List[Dict[str, Any]]:
        out = []
        for cv in self._specs:
            doc_str = cv.doc() if callable(cv.doc) else str(cv.doc or "")
            out.append(
                {
                    "option": cv.option,
                    "default": cv.default,
                    "doc": doc_str,
                    "doc_ru": None,
                    "validator": cv.validator.to_dto() if cv.validator else None,
                }
            )
        return out


class InlineCallProxy:
    def __init__(self, inline_proxy: "InlineProxy", event: Dict[str, Any]) -> None:
        self._inline = inline_proxy
        self._event = event
        self.session_id: str = str(event.get("session_id", ""))
        self.callback_id: str = str(event.get("callback_id", ""))
        self.user_id: int = int(event.get("user_id", 0))
        self.chat_id: Optional[int] = event.get("chat_id")
        self.message_id: Optional[int] = event.get("message_id")
        self.inline_message_id: Optional[str] = event.get("inline_message_id")

    async def edit(self, text: str, reply_markup: Any = None, title: Optional[str] = None, **_kwargs: Any) -> None:
        markup = self._inline.convert_markup(reply_markup)
        await self._inline.bridge.call_host(
            "hikka_edit_form",
            session_id=self.session_id,
            title=title or self._inline.default_title,
            html_text=str(text),
            markup=markup,
        )

    async def answer(self, text: Optional[str] = None, show_alert: bool = False, **_kwargs: Any) -> None:
        await self._inline.bridge.call_host(
            "ui_answer_callback",
            callback_id=self.callback_id,
            text=str(text) if text is not None else None,
            alert=bool(show_alert),
        )

    async def delete(self) -> None:
        await self.edit("<i>Закрыто</i>", reply_markup=[])

    async def unload(self) -> None:
        await self.delete()


class InlineProxy:
    def __init__(self, bridge: WorkerBridge, default_title: str = "Hikka") -> None:
        self.bridge = bridge
        self.default_title = default_title
        self._callbacks: Dict[str, Tuple[Callable[..., Any], Tuple[Any, ...], Dict[str, Any]]] = {}
        self._next_cb = 1
        self.init_complete: bool = True
        self.bot_id: int = 0

    @property
    def bot_username(self) -> str:
        return str(self.bridge.core_info.get("inline_bot_username") or "")

    def convert_markup(self, markup: Any) -> List[List[Dict[str, Any]]]:
        if not markup:
            return []
        if isinstance(markup, dict):
            rows = [[markup]]
        elif isinstance(markup, list) and all(isinstance(x, dict) for x in markup):
            rows = [markup]
        else:
            rows = markup

        out_rows: List[List[Dict[str, Any]]] = []
        for row in rows:
            out_row: List[Dict[str, Any]] = []
            for btn in row if isinstance(row, (list, tuple)) else [row]:
                if not isinstance(btn, dict):
                    continue
                dto: Dict[str, Any] = {"text": str(btn.get("text", "Button"))}
                if btn.get("url"):
                    dto["url"] = str(btn["url"])
                elif btn.get("action"):
                    dto["action"] = str(btn["action"])
                    if "data" in btn:
                        dto["payload"] = str(btn["data"])
                elif callable(btn.get("callback")):
                    cb_id = f"cb_{self._next_cb}"
                    self._next_cb += 1
                    args = tuple(btn.get("args", ()))
                    kwargs = dict(btn.get("kwargs", {}))
                    self._callbacks[cb_id] = (btn["callback"], args, kwargs)
                    dto["callback_id"] = cb_id
                    if "data" in btn:
                        dto["payload"] = str(btn["data"])
                elif "data" in btn:
                    dto["callback_id"] = "data"
                    dto["payload"] = str(btn["data"])
                out_row.append(dto)
            if out_row:
                out_rows.append(out_row)
        return out_rows

    async def form(
        self,
        text: str,
        message: Optional[MessageProxy] = None,
        reply_markup: Any = None,
        title: Optional[str] = None,
        **_kwargs: Any,
    ) -> str:
        chat_id = message.chat_id if message else int(self.bridge.core_info.get("owner_id", 0))
        reply_to = None if (message and message.out) else (message.id if message else None)
        edit_out = message.id if (message and message.out) else None
        markup = self.convert_markup(reply_markup)
        return await self.bridge.call_host(
            "hikka_send_form",
            title=title or self.default_title,
            html_text=str(text),
            markup=markup,
            chat_id=chat_id,
            reply_to=reply_to,
            edit_outgoing_msg_id=edit_out,
        )

    async def list(self, message: MessageProxy, strings: List[str], **_kwargs: Any) -> str:
        joined = "\n".join(str(s) for s in strings)
        return await self.form(joined, message=message)

    async def gallery(self, message: MessageProxy, photos: List[str], captions: Optional[List[str]] = None, **_kwargs: Any) -> str:
        lines = []
        for idx, url in enumerate(photos):
            cap = captions[idx] if captions and idx < len(captions) else f"Item {idx + 1}"
            lines.append(f"• <a href=\"{html_lib.escape(str(url))}\">{html_lib.escape(str(cap))}</a>")
        return await self.form("\n".join(lines) or "<i>Empty gallery</i>", message=message)

    async def dispatch_callback(self, event: Dict[str, Any]) -> None:
        raw_payload = str(event.get("payload", ""))
        cb_id = raw_payload
        try:
            parsed = json.loads(raw_payload)
            if isinstance(parsed, dict) and "id" in parsed:
                cb_id = str(parsed["id"])
        except Exception:
            pass
        entry = self._callbacks.get(cb_id)
        if entry is None:
            return
        fn, args, kwargs = entry
        call = InlineCallProxy(self, event)
        res = fn(call, *args, **kwargs)
        if inspect.isawaitable(res):
            await res


# ---------------------------------------------------------------------------
# Shimmed Modules Builder (loader, utils, hikkatl, telethon, pyrogram)
# ---------------------------------------------------------------------------


def _build_runtime_shims(bridge: WorkerBridge) -> Dict[str, Any]:
    client = ClientProxy(bridge)
    db = DbProxy(bridge)
    inline = InlineProxy(bridge)

    class HikkaModule:
        strings: Dict[str, str] = {"name": "HikkaModule"}
        strings_ru: Dict[str, str] = {}
        _db: DbProxy
        db: DbProxy
        _client: ClientProxy
        client: ClientProxy
        inline: InlineProxy
        config: ModuleConfig

        def _attach_host(self, mod_name: str) -> None:
            self.client = client
            self._client = client
            self.db = db
            self._db = db
            inline.default_title = mod_name
            self.inline = inline
            raw_strings = getattr(type(self), "strings", {})
            raw_ru = getattr(type(self), "strings_ru", {})
            if isinstance(raw_strings, dict):
                self.strings = LocalizedStrings(raw_strings, raw_ru, bridge)
            if not hasattr(self, "config") or not isinstance(self.config, ModuleConfig):
                self.config = ModuleConfig()

        def get(self, key: str, default: Any = None) -> Any:
            return db.get(self.__class__.__name__, key, default)

        def set(self, key: str, value: Any) -> None:
            db.set(self.__class__.__name__, key, value)

        @property
        def tg_id(self) -> int:
            return client.tg_id

        @property
        def allmodules(self) -> Any:
            return types.SimpleNamespace(
                modules=[self],
                lookup=self.lookup,
                commands={},
            )

        def lookup(self, name: str) -> Any:
            mod_name = str(getattr(self, "strings", {}).get("name", self.__class__.__name__))
            if name.lower() in (mod_name.lower(), self.__class__.__name__.lower()):
                return self
            return None

        async def invoke(
            self,
            command: str,
            args: str = "",
            message: Optional[MessageProxy] = None,
            **_kwargs: Any,
        ) -> Any:
            raise NotImplementedError(
                f"Cross-module self.invoke('{command}') is not available in isolated xiks-compat worker"
            )

    # ---- Hikka loader shim ----
    loader_mod = types.ModuleType("loader")
    loader_mod.Module = HikkaModule
    loader_mod.validators = _Validators
    loader_mod.ConfigValue = ConfigValue
    loader_mod.ModuleConfig = ModuleConfig

    def _tds(cls: type) -> type:
        cls._xiks_tds = True  # type: ignore[attr-defined]
        return cls

    def _command(func_or_doc: Any = None, **kwargs: Any) -> Any:
        def _wrap(fn: Callable[..., Any]) -> Callable[..., Any]:
            fn._xiks_is_cmd = True  # type: ignore[attr-defined]
            fn._xiks_ru_doc = kwargs.get("ru_doc")  # type: ignore[attr-defined]
            fn._xiks_en_doc = kwargs.get("en_doc")  # type: ignore[attr-defined]
            fn._xiks_doc = kwargs.get("doc")  # type: ignore[attr-defined]
            if "security" in kwargs:
                fn._xiks_security = kwargs.get("security")  # type: ignore[attr-defined]
            aliases = list(kwargs.get("aliases") or [])
            if kwargs.get("alias"):
                aliases.append(str(kwargs["alias"]))
            fn._xiks_aliases = aliases  # type: ignore[attr-defined]
            return fn

        if callable(func_or_doc):
            return _wrap(func_or_doc)
        return _wrap

    def _watcher(func_or_none: Any = None, **kwargs: Any) -> Any:
        def _wrap(fn: Callable[..., Any]) -> Callable[..., Any]:
            fn._xiks_is_watcher = True  # type: ignore[attr-defined]
            fn._xiks_watcher_opts = kwargs  # type: ignore[attr-defined]
            return fn

        if callable(func_or_none):
            return _wrap(func_or_none)
        return _wrap

    def _loop(interval: int = 60, autostart: bool = True, **_kwargs: Any) -> Callable[[Callable[..., Any]], Callable[..., Any]]:
        def _wrap(fn: Callable[..., Any]) -> Callable[..., Any]:
            fn._xiks_is_loop = True  # type: ignore[attr-defined]
            fn._xiks_loop_interval = int(interval)  # type: ignore[attr-defined]
            fn._xiks_loop_autostart = bool(autostart)  # type: ignore[attr-defined]
            return fn

        return _wrap

    def _mark_flag(attr: str) -> Callable[[Callable[..., Any]], Callable[..., Any]]:
        def _wrap(fn: Callable[..., Any]) -> Callable[..., Any]:
            setattr(fn, attr, True)
            return fn

        return _wrap

    loader_mod.tds = _tds
    loader_mod.command = _command
    loader_mod.watcher = _watcher
    loader_mod.loop = _loop
    loader_mod.owner = _mark_flag("_xiks_owner_only")
    loader_mod.sudo = _mark_flag("_xiks_sudo")
    loader_mod.support = _mark_flag("_xiks_support")
    loader_mod.trusted = _mark_flag("_xiks_trusted")
    loader_mod.unrestricted = _mark_flag("_xiks_unrestricted")

    # ---- Hikka utils shim ----
    utils_mod = types.ModuleType("utils")

    async def _answer(
        message: MessageProxy,
        response: Any,
        parse_mode: Optional[str] = "html",
        reply_markup: Any = None,
        link_preview: bool = False,
        **_kwargs: Any,
    ) -> Any:
        text = str(response[0]) if isinstance(response, (list, tuple)) and response else str(response)
        if reply_markup is not None:
            return await inline.form(text, message=message, reply_markup=reply_markup)
        return await bridge.call_host(
            "telegram_answer",
            message=message._raw,
            html=text,
            opts={
                "parse_html": parse_mode is None or str(parse_mode).lower() in ("html", "htm"),
                "disable_preview": not link_preview,
            },
        )

    def _get_args(message: MessageProxy) -> List[str]:
        if message.args:
            return list(message.args)
        raw = _get_args_raw(message)
        return raw.split() if raw else []

    def _get_args_raw(message: MessageProxy) -> str:
        if message.raw_args:
            return message.raw_args
        if message.stdin:
            return message.stdin
        parts = message.text.split(maxsplit=1)
        return parts[1].strip() if len(parts) > 1 else ""

    def _get_display_name(entity: Any) -> str:
        if entity is None:
            return ""
        title = getattr(entity, "title", None)
        if title:
            return str(title)
        first = str(getattr(entity, "first_name", "") or "")
        last = str(getattr(entity, "last_name", "") or "")
        full = f"{first} {last}".strip()
        if full:
            return full
        username = getattr(entity, "username", None)
        if username:
            return str(username)
        return str(getattr(entity, "id", ""))

    def _get_cpu_usage() -> float:
        try:
            psutil = importlib.import_module("psutil")
            return float(psutil.cpu_percent())
        except Exception:
            try:
                return float(os.getloadavg()[0])
            except Exception:
                return 0.0

    def _get_ram_usage() -> float:
        try:
            psutil = importlib.import_module("psutil")
            return round(psutil.Process(os.getpid()).memory_info().rss / (1024 * 1024), 2)
        except Exception:
            return 0.0

    def _get_ram_usage_total() -> float:
        try:
            psutil = importlib.import_module("psutil")
            return float(psutil.virtual_memory().percent)
        except Exception:
            return 0.0

    def _uptime() -> int:
        return int(max(0.0, time.monotonic() - _WORKER_START_TIME))

    def _formatted_uptime() -> str:
        secs = _uptime()
        h = secs // 3600
        m = (secs % 3600) // 60
        s = secs % 60
        return f"{h:02}:{m:02}:{s:02}"

    def _get_platform_info() -> str:
        return f"{platform.system()} {platform.release()} (Python {platform.python_version()})"

    def _get_link(user: Any, custom: bool = False) -> str:
        _ = custom
        uid = getattr(user, "id", user)
        username = getattr(user, "username", None)
        if username:
            return f"https://t.me/{username}"
        return f"tg://user?id={uid}"

    def _remove_html(text: str, escape: bool = False) -> str:
        cleaned = re.sub(r"<[^>]+>", "", str(text))
        return html_lib.escape(cleaned) if escape else cleaned

    def _is_serializable(obj: Any) -> bool:
        try:
            json.dumps(obj)
            return True
        except Exception:
            return False

    utils_mod.answer = _answer
    utils_mod.get_args = _get_args
    utils_mod.get_args_raw = _get_args_raw
    utils_mod.get_args_html = _get_args_raw
    utils_mod.escape_html = lambda t, quote=True: html_lib.escape(str(t), quote=quote)
    utils_mod.remove_html = _remove_html
    utils_mod.get_chat_id = lambda m: m.chat_id
    utils_mod.rand = lambda a, b: random.randint(int(a), int(b))
    utils_mod.chunks = lambda lst, n: [lst[i : i + n] for i in range(0, len(lst), n)]
    utils_mod.get_display_name = _get_display_name
    utils_mod.get_cpu_usage = _get_cpu_usage
    utils_mod.get_ram_usage = _get_ram_usage
    utils_mod.get_ram_usage_total = _get_ram_usage_total
    utils_mod.uptime = _uptime
    utils_mod.formatted_uptime = _formatted_uptime
    utils_mod.get_platform_info = _get_platform_info
    utils_mod.get_git_hash = lambda: "xiks-compat"
    utils_mod.ascii_face = lambda: "(◕‿◕)"
    utils_mod.get_prefix = lambda: str((bridge.core_info.get("prefixes") or ["."])[0])
    utils_mod.get_link = _get_link
    utils_mod.is_serializable = _is_serializable
    utils_mod.relocate_entities = lambda t, *_a, **_kw: t

    # ---- Pyrogram / Dragon-Userbot shims ----
    pyro_handlers: List[Tuple[Any, Callable[..., Any]]] = []
    modules_help: Dict[str, Dict[str, str]] = {}

    class _PyroFilter:
        def __init__(
            self,
            commands: Optional[List[str]] = None,
            me_only: bool = False,
            text_only: bool = False,
            private_only: bool = False,
            group_only: bool = False,
            regex: Optional[str] = None,
            fn: Optional[Callable[[MessageProxy], bool]] = None,
        ) -> None:
            self.commands = commands or []
            self.me_only = me_only
            self.text_only = text_only
            self.private_only = private_only
            self.group_only = group_only
            self.regex = regex
            self.fn = fn

        def __and__(self, other: "_PyroFilter") -> "_PyroFilter":
            return _PyroFilter(
                commands=self.commands or other.commands,
                me_only=self.me_only or other.me_only,
                text_only=self.text_only or other.text_only,
                private_only=self.private_only or other.private_only,
                group_only=self.group_only or other.group_only,
                regex=self.regex or other.regex,
                fn=lambda m: (self.matches(m) and other.matches(m)),
            )

        def __or__(self, other: "_PyroFilter") -> "_PyroFilter":
            return _PyroFilter(
                commands=list(dict.fromkeys([*self.commands, *other.commands])),
                fn=lambda m: (self.matches(m) or other.matches(m)),
            )

        def __invert__(self) -> "_PyroFilter":
            return _PyroFilter(fn=lambda m: not self.matches(m))

        def matches(self, msg: MessageProxy) -> bool:
            if self.fn is not None:
                return bool(self.fn(msg))
            if self.me_only and not msg.out:
                return False
            if self.text_only and not msg.text:
                return False
            if self.private_only and not msg.is_private:
                return False
            if self.group_only and not msg.is_group:
                return False
            if self.regex and not re.search(self.regex, msg.text):
                return False
            return True

    class _PyroFilters:
        me = _PyroFilter(me_only=True)
        text = _PyroFilter(text_only=True)
        private = _PyroFilter(private_only=True)
        group = _PyroFilter(group_only=True)
        all = _PyroFilter()

        @staticmethod
        def command(cmds: Any, prefixes: Any = ".") -> _PyroFilter:
            _ = prefixes
            lst = [str(cmds).lower()] if isinstance(cmds, str) else [str(c).lower() for c in cmds]
            return _PyroFilter(commands=lst)

        @staticmethod
        def regex(pattern: str) -> _PyroFilter:
            return _PyroFilter(regex=pattern)

    class _PyroClient:
        @staticmethod
        def on_message(flt: Optional[_PyroFilter] = None) -> Callable[[Callable[..., Any]], Callable[..., Any]]:
            def _wrap(fn: Callable[..., Any]) -> Callable[..., Any]:
                pyro_handlers.append((flt or _PyroFilters.all, fn))
                return fn

            return _wrap

    pyro_mod = types.ModuleType("pyrogram")
    pyro_mod.Client = _PyroClient
    pyro_mod.filters = _PyroFilters
    pyro_types = types.ModuleType("pyrogram.types")
    pyro_types.Message = MessageProxy
    pyro_types.User = PeerProxy
    pyro_types.Chat = PeerProxy
    pyro_filters_mod = types.ModuleType("pyrogram.filters")
    for attr in dir(_PyroFilters):
        if not attr.startswith("_"):
            setattr(pyro_filters_mod, attr, getattr(_PyroFilters, attr))
    pyro_enums = types.ModuleType("pyrogram.enums")
    pyro_enums.ParseMode = types.SimpleNamespace(HTML="html", MARKDOWN="md")

    dragon_utils = types.ModuleType("utils.misc")
    dragon_utils.modules_help = modules_help
    dragon_utils.prefix = "."
    dragon_scripts = types.ModuleType("utils.scripts")
    dragon_scripts.import_library = lambda name, *_a, **_kw: importlib.import_module(name)

    class _DynamicStubModule(types.ModuleType):
        def __init__(self, mod_name: str, factory: Callable[[str], Any]) -> None:
            super().__init__(mod_name)
            self._factory = factory

        def __getattr__(self, item: str) -> Any:
            if item.startswith("__") and item.endswith("__"):
                raise AttributeError(item)
            val = self._factory(item)
            setattr(self, item, val)
            return val

    # Register synthetic package hierarchy in sys.modules
    pkg_root = types.ModuleType("_xiks_compat_pkg")
    pkg_root.__path__ = []
    pkg_root.__version__ = (1, 6, 3)  # type: ignore[attr-defined]
    pkg_mods = types.ModuleType("_xiks_compat_pkg.modules")
    pkg_mods.__path__ = []

    version_mod = types.ModuleType("version")
    version_mod.__version__ = (1, 6, 3)  # type: ignore[attr-defined]
    version_mod.branch = "master"  # type: ignore[attr-defined]
    version_mod.build = "xiks"  # type: ignore[attr-defined]

    security_mod = types.ModuleType("security")
    security_mod.ALL = 0  # type: ignore[attr-defined]
    security_mod.OWNER = 1 << 0  # type: ignore[attr-defined]
    security_mod.SUDO = 1 << 1  # type: ignore[attr-defined]
    security_mod.SUPPORT = 1 << 2  # type: ignore[attr-defined]
    security_mod.GROUP_OWNER = 1 << 3  # type: ignore[attr-defined]
    security_mod.GROUP_ADMIN = 1 << 4  # type: ignore[attr-defined]
    security_mod.GROUP_ADMIN_ADD_ADMINS = 1 << 5  # type: ignore[attr-defined]
    security_mod.GROUP_ADMIN_BAN_USERS = 1 << 6  # type: ignore[attr-defined]
    security_mod.GROUP_ADMIN_CHANGE_INFO = 1 << 7  # type: ignore[attr-defined]
    security_mod.GROUP_ADMIN_DELETE_MESSAGES = 1 << 8  # type: ignore[attr-defined]
    security_mod.GROUP_ADMIN_INVITE_USERS = 1 << 9  # type: ignore[attr-defined]
    security_mod.GROUP_ADMIN_PIN_MESSAGES = 1 << 10  # type: ignore[attr-defined]
    security_mod.GROUP_MEMBER = 1 << 11  # type: ignore[attr-defined]
    security_mod.PM = 1 << 12  # type: ignore[attr-defined]
    security_mod.DEFAULT_PERMISSIONS = 0  # type: ignore[attr-defined]
    security_mod.BITMAP = {  # type: ignore[attr-defined]
        "owner": security_mod.OWNER,
        "sudo": security_mod.SUDO,
        "support": security_mod.SUPPORT,
        "group_owner": security_mod.GROUP_OWNER,
        "group_admin": security_mod.GROUP_ADMIN,
        "group_member": security_mod.GROUP_MEMBER,
        "pm": security_mod.PM,
    }

    pkg_root.loader = loader_mod  # type: ignore[attr-defined]
    pkg_root.utils = utils_mod  # type: ignore[attr-defined]
    pkg_root.version = version_mod  # type: ignore[attr-defined]
    pkg_root.security = security_mod  # type: ignore[attr-defined]
    sys.modules["_xiks_compat_pkg"] = pkg_root
    sys.modules["_xiks_compat_pkg.modules"] = pkg_mods
    sys.modules["_xiks_compat_pkg.loader"] = loader_mod
    sys.modules["_xiks_compat_pkg.utils"] = utils_mod
    sys.modules["_xiks_compat_pkg.version"] = version_mod
    sys.modules["_xiks_compat_pkg.security"] = security_mod

    hikka_pkg = types.ModuleType("hikka")
    hikka_pkg.__path__ = []
    hikka_pkg.__version__ = (1, 6, 3)  # type: ignore[attr-defined]
    hikka_pkg.loader = loader_mod  # type: ignore[attr-defined]
    hikka_pkg.utils = utils_mod  # type: ignore[attr-defined]
    hikka_pkg.version = version_mod  # type: ignore[attr-defined]
    hikka_pkg.security = security_mod  # type: ignore[attr-defined]
    sys.modules["hikka"] = hikka_pkg
    sys.modules["hikka.loader"] = loader_mod
    sys.modules["hikka.utils"] = utils_mod
    sys.modules["hikka.version"] = version_mod
    sys.modules["hikka.security"] = security_mod
    sys.modules["loader"] = loader_mod
    sys.modules["utils"] = utils_mod
    sys.modules["version"] = version_mod
    sys.modules["security"] = security_mod
    sys.modules["utils.misc"] = dragon_utils
    sys.modules["utils.scripts"] = dragon_scripts

    def _tl_stub_factory(cls_name: str) -> type:
        return type(cls_name, (), {"__init__": lambda self, *_a, **_kw: None})

    class _BaseRPCError(Exception):
        def __init__(self, *args: Any, **kwargs: Any) -> None:
            super().__init__(*args)
            self.seconds = kwargs.get("seconds", 5)

    # Full dynamic hikkatl & telethon shims (with __version__, utils, events, tl.functions submodules, errors)
    for tl_name in ("hikkatl", "telethon"):
        tl_ver_str = "2.0.0" if tl_name == "hikkatl" else "1.36.0"
        tl_mod = types.ModuleType(tl_name)
        tl_mod.__path__ = []
        tl_mod.__version__ = tl_ver_str  # type: ignore[attr-defined]
        tl_mod.TelegramClient = ClientProxy  # type: ignore[attr-defined]

        tl_ver_mod = types.ModuleType(f"{tl_name}.version")
        tl_ver_mod.__version__ = tl_ver_str  # type: ignore[attr-defined]
        tl_ver_mod.version = tl_ver_str  # type: ignore[attr-defined]

        tl_types = _DynamicStubModule(f"{tl_name}.types", _tl_stub_factory)
        tl_types.Message = MessageProxy  # type: ignore[attr-defined]
        tl_types.User = PeerProxy  # type: ignore[attr-defined]
        tl_types.Chat = PeerProxy  # type: ignore[attr-defined]
        tl_types.Channel = PeerProxy  # type: ignore[attr-defined]

        tl_tl_types = _DynamicStubModule(f"{tl_name}.tl.types", _tl_stub_factory)
        tl_tl_types.Message = MessageProxy  # type: ignore[attr-defined]
        tl_tl_types.User = PeerProxy  # type: ignore[attr-defined]
        tl_tl_types.Chat = PeerProxy  # type: ignore[attr-defined]
        tl_tl_types.Channel = PeerProxy  # type: ignore[attr-defined]

        tl_alltl = types.ModuleType(f"{tl_name}.tl.alltlobjects")
        tl_alltl.LAYER = 181  # type: ignore[attr-defined]
        tl_alltl.tlobjects = {}  # type: ignore[attr-defined]

        tl_funcs = _DynamicStubModule(f"{tl_name}.tl.functions", _tl_stub_factory)
        tl_funcs.__path__ = []

        tl_tl = types.ModuleType(f"{tl_name}.tl")
        tl_tl.__path__ = []
        tl_tl.types = tl_tl_types  # type: ignore[attr-defined]
        tl_tl.functions = tl_funcs  # type: ignore[attr-defined]
        tl_tl.alltlobjects = tl_alltl  # type: ignore[attr-defined]
        tl_tl.TLObject = object  # type: ignore[attr-defined]
        tl_tl.TLRequest = object  # type: ignore[attr-defined]

        tl_errors = _DynamicStubModule(
            f"{tl_name}.errors",
            lambda ename: type(ename, (_BaseRPCError,), {}),
        )
        tl_errors.RPCError = _BaseRPCError  # type: ignore[attr-defined]
        for err_cls_name in (
            "FloodWaitError",
            "MessageNotModifiedError",
            "MessageIdInvalidError",
            "ChatWriteForbiddenError",
            "UserIsBlockedError",
            "PeerIdInvalidError",
            "ChannelPrivateError",
            "BadRequestError",
            "UnauthorizedError",
        ):
            setattr(tl_errors, err_cls_name, type(err_cls_name, (_BaseRPCError,), {}))

        tl_events = _DynamicStubModule(
            f"{tl_name}.events",
            lambda ev_name: type(ev_name, (), {"Event": MessageProxy}),
        )
        for ev_cls_name in (
            "NewMessage",
            "MessageEdited",
            "MessageDeleted",
            "CallbackQuery",
            "InlineQuery",
            "ChatAction",
            "UserUpdate",
        ):
            setattr(tl_events, ev_cls_name, type(ev_cls_name, (), {"Event": MessageProxy}))

        tl_utils = _DynamicStubModule(
            f"{tl_name}.utils",
            lambda _name: (lambda *a, **kw: None),
        )
        tl_utils.get_display_name = _get_display_name  # type: ignore[attr-defined]
        tl_utils.get_peer_id = lambda p: int(getattr(p, "id", p))  # type: ignore[attr-defined]
        tl_utils.get_input_peer = lambda p: p  # type: ignore[attr-defined]
        tl_utils.resolve_id = lambda mid: (abs(int(mid)), None)  # type: ignore[attr-defined]
        tl_utils.escape_html = utils_mod.escape_html  # type: ignore[attr-defined]

        tl_helpers = _DynamicStubModule(f"{tl_name}.helpers", lambda _n: (lambda *a, **kw: None))
        tl_sync = types.ModuleType(f"{tl_name}.sync")
        tl_sync.sync = lambda *a, **kw: None  # type: ignore[attr-defined]

        tl_mod.version = tl_ver_mod  # type: ignore[attr-defined]
        tl_mod.types = tl_types  # type: ignore[attr-defined]
        tl_mod.tl = tl_tl  # type: ignore[attr-defined]
        tl_mod.functions = tl_funcs  # type: ignore[attr-defined]
        tl_mod.errors = tl_errors  # type: ignore[attr-defined]
        tl_mod.events = tl_events  # type: ignore[attr-defined]
        tl_mod.utils = tl_utils  # type: ignore[attr-defined]
        tl_mod.helpers = tl_helpers  # type: ignore[attr-defined]
        tl_mod.sync = tl_sync  # type: ignore[attr-defined]

        sys.modules[tl_name] = tl_mod
        sys.modules[f"{tl_name}.version"] = tl_ver_mod
        sys.modules[f"{tl_name}.types"] = tl_types
        sys.modules[f"{tl_name}.tl"] = tl_tl
        sys.modules[f"{tl_name}.tl.types"] = tl_tl_types
        sys.modules[f"{tl_name}.tl.functions"] = tl_funcs
        sys.modules[f"{tl_name}.tl.alltlobjects"] = tl_alltl
        sys.modules[f"{tl_name}.errors"] = tl_errors
        sys.modules[f"{tl_name}.events"] = tl_events
        sys.modules[f"{tl_name}.utils"] = tl_utils
        sys.modules[f"{tl_name}.helpers"] = tl_helpers
        sys.modules[f"{tl_name}.sync"] = tl_sync

        for sub in (
            "messages",
            "channels",
            "users",
            "chats",
            "account",
            "auth",
            "contacts",
            "photos",
            "payments",
            "phone",
            "stats",
            "stickers",
            "folders",
            "updates",
            "upload",
            "help",
            "bots",
            "stories",
        ):
            fn_sub = _DynamicStubModule(f"{tl_name}.tl.functions.{sub}", _tl_stub_factory)
            setattr(tl_funcs, sub, fn_sub)
            sys.modules[f"{tl_name}.tl.functions.{sub}"] = fn_sub

    pyro_mod.__version__ = "2.0.106"  # type: ignore[attr-defined]
    pyro_errors = _DynamicStubModule(
        "pyrogram.errors",
        lambda ename: type(ename, (_BaseRPCError,), {}),
    )
    pyro_errors.RPCError = _BaseRPCError  # type: ignore[attr-defined]
    pyro_errors.FloodWait = type("FloodWait", (_BaseRPCError,), {})  # type: ignore[attr-defined]
    pyro_mod.errors = pyro_errors  # type: ignore[attr-defined]
    sys.modules["pyrogram"] = pyro_mod
    sys.modules["pyrogram.types"] = pyro_types
    sys.modules["pyrogram.filters"] = pyro_filters_mod
    sys.modules["pyrogram.enums"] = pyro_enums
    sys.modules["pyrogram.errors"] = pyro_errors

    return {
        "bridge": bridge,
        "client": client,
        "db": db,
        "inline": inline,
        "HikkaModule": HikkaModule,
        "pyro_handlers": pyro_handlers,
        "modules_help": modules_help,
    }


# ---------------------------------------------------------------------------
# Module Inspection & Event Runtime
# ---------------------------------------------------------------------------


def _parse_requires(source: str) -> List[str]:
    reqs: List[str] = []
    for line in source.splitlines()[:60]:
        m = re.match(r"^\s*#\s*requires:\s*(.+)$", line)
        if m:
            for item in m.group(1).split():
                pkg = item.strip()
                if pkg and pkg not in reqs:
                    reqs.append(pkg)
    return reqs


def _parse_meta(source: str) -> Dict[str, str]:
    meta: Dict[str, str] = {}
    for line in source.splitlines()[:60]:
        m = re.match(r"^\s*#\s*meta\s+([a-zA-Z0-9_]+):\s*(.+)$", line)
        if m:
            meta[m.group(1).lower()] = m.group(2).strip()
    return meta


class LoadedPythonModule:
    def __init__(self, bridge: WorkerBridge, shims: Dict[str, Any]) -> None:
        self.bridge = bridge
        self.shims = shims
        self.hikka_instance: Any = None
        self.commands: Dict[str, Tuple[Callable[..., Any], bool]] = {}  # name -> (fn, is_pyrogram)
        self.watchers: List[Tuple[str, Optional[Any], Callable[..., Any], bool]] = []
        self.loops: Dict[str, Callable[..., Any]] = {}

    def load_file(self, path_str: str, dialect_hint: str) -> Dict[str, Any]:
        path = Path(path_str).resolve()
        source = path.read_text(encoding="utf-8", errors="replace")
        requires = _parse_requires(source)
        meta = _parse_meta(source)

        mod_stem = re.sub(r"[^a-zA-Z0-9_]", "_", path.stem)
        spec_name = f"_xiks_compat_pkg.modules.{mod_stem}"
        spec = importlib.util.spec_from_file_location(spec_name, str(path))
        if spec is None or spec.loader is None:
            raise RuntimeError(f"Unable to create module spec for {path}")
        py_mod = importlib.util.module_from_spec(spec)
        py_mod.__package__ = "_xiks_compat_pkg.modules"
        sys.modules[spec_name] = py_mod
        spec.loader.exec_module(py_mod)

        HikkaModule = self.shims["HikkaModule"]
        hikka_cls = None
        for _, obj in inspect.getmembers(py_mod, inspect.isclass):
            if obj is not HikkaModule and issubclass(obj, HikkaModule) and obj.__module__ == py_mod.__name__:
                hikka_cls = obj
                break

        if hikka_cls is not None:
            return self._register_hikka(path, hikka_cls, meta, requires, dialect_hint)
        return self._register_pyrogram(path, py_mod, meta, requires, dialect_hint)

    def _register_hikka(
        self,
        path: Path,
        cls: type,
        meta: Dict[str, str],
        requires: List[str],
        dialect_hint: str,
    ) -> Dict[str, Any]:
        instance = cls()
        raw_strings = dict(getattr(cls, "strings", {}) or {})
        raw_ru = dict(getattr(cls, "strings_ru", {}) or {})
        mod_name = raw_strings.get("name") or cls.__name__
        mod_id = f"hikka.{re.sub(r'[^a-z0-9_]+', '_', mod_name.lower()).strip('_') or path.stem.lower()}"
        self.bridge.module_id = mod_id
        instance._attach_host(mod_name)
        self.hikka_instance = instance

        cmds_dto: List[Dict[str, Any]] = []
        watchers_dto: List[Dict[str, Any]] = []
        loops_dto: List[Dict[str, Any]] = []

        for attr_name, member in inspect.getmembers(instance):
            if attr_name.startswith("_") or not callable(member):
                continue
            fn = getattr(member, "__func__", member)
            is_marked_cmd = bool(getattr(fn, "_xiks_is_cmd", False))
            if is_marked_cmd or (attr_name.endswith("cmd") and len(attr_name) > 3):
                cmd_name = (
                    attr_name[:-3].lower()
                    if (attr_name.endswith("cmd") and len(attr_name) > 3)
                    else attr_name.lower()
                )
                doc = getattr(fn, "_xiks_doc", None) or inspect.getdoc(fn) or f"Hikka command {cmd_name}"
                ru_doc = getattr(fn, "_xiks_ru_doc", None)
                aliases = [str(a).lower() for a in getattr(fn, "_xiks_aliases", [])]
                security_label: Optional[str] = None
                sudo = False
                owner_only = True
                if getattr(fn, "_xiks_unrestricted", False):
                    security_label = "public"
                    owner_only = False
                elif (
                    getattr(fn, "_xiks_sudo", False)
                    or getattr(fn, "_xiks_support", False)
                    or getattr(fn, "_xiks_trusted", False)
                ):
                    security_label = "sudo"
                    sudo = True
                    owner_only = False
                elif getattr(fn, "_xiks_owner_only", False):
                    security_label = "owner"
                    owner_only = True
                elif hasattr(fn, "_xiks_security"):
                    sec_val = getattr(fn, "_xiks_security")
                    if isinstance(sec_val, str):
                        low = sec_val.strip().lower()
                        if low in ("all", "public", "unrestricted"):
                            security_label = "public"
                            owner_only = False
                        elif low in ("sudo", "support", "trusted"):
                            security_label = "sudo"
                            sudo = True
                            owner_only = False
                        elif low == "owner":
                            security_label = "owner"
                            owner_only = True
                    elif isinstance(sec_val, int):
                        if sec_val == 0:
                            security_label = "public"
                            owner_only = False
                        elif sec_val & ((1 << 1) | (1 << 2)):
                            # Redirect both Hikka security.SUDO and security.SUPPORT -> sudo.
                            security_label = "sudo"
                            sudo = True
                            owner_only = False
                        elif sec_val & (1 << 0):
                            security_label = "owner"
                            owner_only = True

                bound = getattr(instance, attr_name)
                self.commands[cmd_name] = (bound, False)
                for a in aliases:
                    self.commands[a] = (bound, False)

                cmds_dto.append(
                    {
                        "name": cmd_name,
                        "doc": doc,
                        "ru_doc": ru_doc,
                        "usage": None,
                        "aliases": aliases,
                        "owner_only": owner_only,
                        "sudo": sudo,
                        "security": security_label,
                    }
                )
            elif getattr(fn, "_xiks_is_watcher", False) or attr_name == "watcher":
                opts = getattr(fn, "_xiks_watcher_opts", {})
                wid = f"watcher_{attr_name}"
                bound = getattr(instance, attr_name)
                self.watchers.append((wid, opts, bound, False))
                watchers_dto.append(
                    {
                        "id": wid,
                        "incoming": bool(opts.get("in_", True)),
                        "outgoing": bool(opts.get("out", True)),
                        "regex": opts.get("regex"),
                        "only_commands": False,
                    }
                )
            elif getattr(fn, "_xiks_is_loop", False):
                self.loops[attr_name] = getattr(instance, attr_name)
                loops_dto.append(
                    {
                        "name": attr_name,
                        "interval_secs": int(getattr(fn, "_xiks_loop_interval", 60)),
                        "autostart": bool(getattr(fn, "_xiks_loop_autostart", True)),
                    }
                )

        cfg = instance.config.to_dto_list() if isinstance(instance.config, ModuleConfig) else []
        dialect = "hikka" if dialect_hint == "auto" else dialect_hint
        dto = {
            "id": mod_id,
            "name": mod_name,
            "version": str(getattr(cls, "__version__", meta.get("version", "1.0.0"))),
            "author": meta.get("developer", str(getattr(cls, "__author__", "community"))),
            "description": inspect.getdoc(cls) or f"Hikka module {mod_name}",
            "strings": {k: str(v) for k, v in raw_strings.items()},
            "strings_ru": {k: str(v) for k, v in raw_ru.items()},
            "commands": cmds_dto,
            "watchers": watchers_dto,
            "loops": loops_dto,
            "config": cfg,
        }
        return {"type": "hikka_module_loaded", "dialect": dialect, "dto": dto, "requires": requires}

    def _register_pyrogram(
        self,
        path: Path,
        py_mod: Any,
        meta: Dict[str, str],
        requires: List[str],
        dialect_hint: str,
    ) -> Dict[str, Any]:
        handlers = list(self.shims["pyro_handlers"])
        modules_help: Dict[str, Dict[str, str]] = self.shims["modules_help"]

        mod_name = next(iter(modules_help.keys()), path.stem)
        mod_id = f"pyro.{re.sub(r'[^a-z0-9_]+', '_', mod_name.lower()).strip('_') or path.stem.lower()}"
        self.bridge.module_id = mod_id

        help_entries: Dict[str, str] = {}
        for _, cmap in modules_help.items():
            if isinstance(cmap, dict):
                help_entries.update(cmap)

        cmds_dto: List[Dict[str, Any]] = []
        watchers_dto: List[Dict[str, Any]] = []

        for idx, (flt, fn) in enumerate(handlers):
            cmds = list(getattr(flt, "commands", []) or [])
            if cmds:
                primary = cmds[0].lower()
                aliases = [c.lower() for c in cmds[1:]]
                self.commands[primary] = (fn, True)
                for a in aliases:
                    self.commands[a] = (fn, True)

                usage = None
                doc = inspect.getdoc(fn) or f"Pyrogram command {primary}"
                for sig, desc in help_entries.items():
                    head = sig.strip().split(maxsplit=1)[0].lstrip("./!").lower()
                    if head == primary:
                        usage = sig.strip()[len(sig.strip().split(maxsplit=1)[0]) :].strip() or None
                        doc = str(desc)
                        break

                cmds_dto.append(
                    {
                        "name": primary,
                        "doc": doc,
                        "ru_doc": None,
                        "usage": usage,
                        "aliases": aliases,
                        "owner_only": bool(getattr(flt, "me_only", True)),
                        "sudo": False,
                    }
                )
            else:
                wid = f"pyro_watcher_{idx}"
                self.watchers.append((wid, flt, fn, True))
                watchers_dto.append(
                    {
                        "id": wid,
                        "incoming": not bool(getattr(flt, "me_only", False)),
                        "outgoing": True,
                        "regex": getattr(flt, "regex", None),
                        "only_commands": False,
                    }
                )

        dialect = "dragon_pyrogram" if dialect_hint == "auto" else dialect_hint
        dto = {
            "id": mod_id,
            "name": str(mod_name),
            "version": str(getattr(py_mod, "__version__", meta.get("version", "1.0.0"))),
            "author": meta.get("developer", "community"),
            "description": inspect.getdoc(py_mod) or f"Pyrogram/Dragon module {mod_name}",
            "strings": {},
            "strings_ru": {},
            "commands": cmds_dto,
            "watchers": watchers_dto,
            "loops": [],
            "config": [],
        }
        return {"type": "hikka_module_loaded", "dialect": dialect, "dto": dto, "requires": requires}

    async def on_load(self) -> None:
        self.bridge.core_info = await self.bridge.call_host("core_info")
        await self.shims["db"].preload()
        if self.hikka_instance is not None:
            cfg = getattr(self.hikka_instance, "config", None)
            if isinstance(cfg, ModuleConfig):
                for key in list(cfg.keys()):
                    val = await self.bridge.call_host("config_get", key=key)
                    if val is not None:
                        cfg[key] = val
            cr = getattr(self.hikka_instance, "client_ready", None)
            if callable(cr):
                res = cr(self.shims["client"], self.shims["db"])
                if inspect.isawaitable(res):
                    await res

    async def on_config_changed(self, key: str, value: Any) -> None:
        if self.hikka_instance is not None:
            cfg = getattr(self.hikka_instance, "config", None)
            if isinstance(cfg, ModuleConfig):
                cfg[key] = value
                for spec in cfg._specs:
                    if spec.option == key and callable(spec.on_change):
                        r = spec.on_change(value)
                        if inspect.isawaitable(r):
                            await r

    async def on_command(self, inv: Dict[str, Any]) -> None:
        cmd = str(inv.get("command", "")).lower()
        entry = self.commands.get(cmd)
        if entry is None:
            raise RuntimeError(f"Command '{cmd}' is not registered in Python worker")
        fn, is_pyrogram = entry
        msg = MessageProxy(self.bridge, inv["message"], inv=inv)
        res = fn(self.shims["client"], msg) if is_pyrogram else fn(msg)
        if inspect.isawaitable(res):
            await res
        await self.bridge.flush_background()

    async def on_watcher(self, raw_msg: Dict[str, Any]) -> None:
        msg = MessageProxy(self.bridge, raw_msg)
        for _wid, matcher, fn, is_pyrogram in self.watchers:
            if is_pyrogram:
                if matcher is not None and not matcher.matches(msg):
                    continue
                res = fn(self.shims["client"], msg)
            else:
                opts = matcher if isinstance(matcher, dict) else {}
                if opts.get("out") is False and msg.out:
                    continue
                if opts.get("in_") is False and not msg.out:
                    continue
                if opts.get("only_pm") and not msg.is_private:
                    continue
                if opts.get("only_groups") and not msg.is_group:
                    continue
                if opts.get("only_messages") and not msg.text:
                    continue
                if opts.get("no_commands"):
                    prefixes = self.bridge.core_info.get("prefixes") or ["."]
                    if any(msg.text.lstrip().startswith(p) for p in prefixes if p):
                        continue
                if opts.get("startswith") and not msg.text.startswith(str(opts["startswith"])):
                    continue
                if opts.get("endswith") and not msg.text.endswith(str(opts["endswith"])):
                    continue
                if opts.get("contains") and str(opts["contains"]) not in msg.text:
                    continue
                if opts.get("regex") and not re.search(str(opts["regex"]), msg.text):
                    continue
                res = fn(msg)
            if inspect.isawaitable(res):
                await res
        await self.bridge.flush_background()

    async def on_callback(self, event: Dict[str, Any]) -> None:
        await self.shims["inline"].dispatch_callback(event)
        await self.bridge.flush_background()

    async def on_tick(self, loop_name: str) -> None:
        fn = self.loops.get(loop_name)
        if fn is None:
            return
        res = fn()
        if inspect.isawaitable(res):
            await res
        await self.bridge.flush_background()


async def main() -> None:
    loop = asyncio.get_running_loop()
    in_queue: asyncio.Queue[Optional[str]] = asyncio.Queue()

    def _stdin_reader() -> None:
        try:
            while True:
                line = sys.stdin.readline()
                if not line:
                    break
                loop.call_soon_threadsafe(in_queue.put_nowait, line)
        finally:
            loop.call_soon_threadsafe(in_queue.put_nowait, None)

    threading.Thread(target=_stdin_reader, name="xiks-stdin-reader", daemon=True).start()

    bridge = WorkerBridge(loop)
    shims = _build_runtime_shims(bridge)
    runtime = LoadedPythonModule(bridge, shims)

    async def _run_ack(module_id: str, coro: Any) -> None:
        try:
            await coro
            _send_proto({"type": "event_ack", "module_id": module_id, "ok": True, "error": None})
        except Exception as exc:
            traceback.print_exc(file=sys.stderr)
            _send_proto({"type": "event_ack", "module_id": module_id, "ok": False, "error": str(exc)})

    while True:
        raw_line = await in_queue.get()
        if raw_line is None:
            break
        raw_line = raw_line.strip()
        if not raw_line:
            continue
        try:
            msg = json.loads(raw_line)
        except Exception as exc:
            print(f"[xiks-worker] malformed json: {exc}", file=sys.stderr)
            continue

        mtype = msg.get("type")
        if mtype == "host_reply":
            bridge.resolve_reply(int(msg["call_id"]), bool(msg["ok"]), msg.get("payload"))
        elif mtype == "load_module":
            try:
                loaded_evt = runtime.load_file(str(msg["path"]), str(msg.get("dialect", "auto")))
                _send_proto(loaded_evt)
            except Exception as exc:
                traceback.print_exc(file=sys.stderr)
                _send_proto(
                    {"type": "event_ack", "module_id": bridge.module_id, "ok": False, "error": str(exc)}
                )
        elif mtype == "on_load":
            loop.create_task(_run_ack(str(msg["module_id"]), runtime.on_load()))
        elif mtype == "on_unload":
            _send_proto({"type": "event_ack", "module_id": str(msg["module_id"]), "ok": True, "error": None})
        elif mtype == "on_config_changed":
            loop.create_task(
                _run_ack(str(msg["module_id"]), runtime.on_config_changed(str(msg["key"]), msg.get("value")))
            )
        elif mtype == "on_command":
            loop.create_task(_run_ack(str(msg["module_id"]), runtime.on_command(msg["invocation"])))
        elif mtype == "on_watcher":
            loop.create_task(_run_ack(str(msg["module_id"]), runtime.on_watcher(msg["message"])))
        elif mtype == "on_callback":
            loop.create_task(_run_ack(str(msg["module_id"]), runtime.on_callback(msg["event"])))
        elif mtype == "on_inline_query":
            _send_proto({"type": "event_ack", "module_id": str(msg["module_id"]), "ok": True, "error": None})
        elif mtype == "on_tick":
            loop.create_task(_run_ack(str(msg["module_id"]), runtime.on_tick(str(msg["loop_name"]))))
        elif mtype == "shutdown":
            break


if __name__ == "__main__":
    asyncio.run(main())
