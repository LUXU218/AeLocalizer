"""OpenAI 兼容客户端：只用标准库，零依赖。

为什么不用 requests / openai SDK：
  · 打包体积（每 MB 都影响安装包）
  · 用户可能在内网/离线环境，依赖越少越好
  · 协议足够简单，urllib 完全够用

支持：任何 OpenAI 兼容端点（DeepSeek / OpenAI / 通义 / 智谱 / Kimi /
      硅基流动 / Ollama 本地 / 自建 vLLM）。只要它能吃 /chat/completions。
"""
from __future__ import annotations

import http.client
import json
import socket
import ssl
import time
import urllib.error
import urllib.request
from dataclasses import dataclass, field
from typing import Any, Dict, List, Optional

from .providers import AIConfig
from ..native_backend import selected


_HTTP_FAILURES = {
    400: "翻译服务拒绝了请求，请检查接口设置和模型。",
    401: "翻译服务的 API Key 校验失败，请检查密钥。",
    402: "翻译服务余额不足。补足余额后可重试待处理词条。",
    403: "翻译服务拒绝访问，请检查 API Key 和模型权限。",
    404: "找不到翻译接口或模型，请检查接口地址和模型名称。",
    408: "翻译服务请求超时，请稍后重试。",
    429: "翻译服务请求过于频繁或已达到配额，请稍后重试。",
}


class AIError(Exception):
    """调用失败（网络/鉴权/协议/限流）。"""

    def __init__(self, message: str, *, retryable: bool = False, status: int = 0):
        if status:
            detail = _HTTP_FAILURES.get(status, "翻译服务暂时无法完成请求。")
            message = f"{detail}（HTTP {status}）"
        super().__init__(message)
        self.retryable = retryable
        self.status = status


@dataclass
class Usage:
    prompt_tokens: int = 0
    completion_tokens: int = 0
    total_tokens: int = 0

    def add(self, other: "Usage") -> None:
        self.prompt_tokens += other.prompt_tokens
        self.completion_tokens += other.completion_tokens
        self.total_tokens += other.total_tokens


@dataclass
class ChatResult:
    text: str
    usage: Usage = field(default_factory=Usage)
    model: str = ""
    elapsed: float = 0.0
    finish_reason: str = ""


class ChatClient:
    """最小可用的 chat/completions 客户端。"""

    def __init__(self, config: AIConfig, *, timeout: float = 60.0):
        self.config = config.resolved()
        self.timeout = timeout
        self._native = selected()
        self._transport = None

    def _headers(self) -> Dict[str, str]:
        h = {
            "Content-Type": "application/json",
            "Accept": "application/json",
            "User-Agent": "AeLocalizer/0.1",
        }
        if self.config.api_key:
            h["Authorization"] = "Bearer " + self.config.api_key
        return h

    def _payload(self, messages: List[Dict[str, str]], *, max_tokens: int = 2048) -> bytes:
        body: Dict[str, Any] = {
            "model": self.config.model,
            "messages": messages,
            "temperature": self.config.temperature,
            "max_tokens": max_tokens,
            "stream": False,
        }
        return json.dumps(body, ensure_ascii=False).encode("utf-8")

    def chat(self, messages: List[Dict[str, str]], *, max_tokens: int = 2048) -> ChatResult:
        t0 = time.time()
        try:
            url = self.config.endpoint()
            data = self._payload(messages, max_tokens=max_tokens)
            if self._native is None:
                req = urllib.request.Request(url, data=data, headers=self._headers(), method="POST")
                with urllib.request.urlopen(req, timeout=self.timeout) as resp:
                    raw = resp.read()
            else:
                try:
                    if self._transport is None:
                        self._transport = self._native.ModelTransport()
                    raw = self._transport.post(url, self.config.api_key, data, self.timeout)
                except self._native.ModelServiceError as exc:
                    message, retryable, status = exc.args
                    raise AIError(message, retryable=retryable, status=status) from None
        except urllib.error.HTTPError as exc:
            retryable = exc.code in (408, 429, 500, 502, 503, 504)
            with exc:
                raise AIError("", retryable=retryable, status=exc.code) from None
        except urllib.error.URLError as exc:
            if isinstance(exc.reason, ssl.SSLCertVerificationError):
                raise AIError("无法验证翻译服务的证书。") from None
            raise AIError("无法连接翻译服务，请检查网络或接口地址。", retryable=True) from None
        except socket.timeout:
            raise AIError("翻译服务请求超时，请稍后重试。", retryable=True) from None
        except (OSError, http.client.HTTPException):
            raise AIError("翻译服务连接中断，请稍后重试。", retryable=True) from None
        except ValueError:
            raise AIError("翻译接口地址或请求配置不正确。") from None

        elapsed = time.time() - t0
        try:
            obj = json.loads(raw.decode("utf-8"))
        except (UnicodeError, ValueError):
            raise AIError("翻译服务返回的数据格式不正确。") from None

        choices = obj.get("choices") if isinstance(obj, dict) else None
        if not isinstance(choices, list) or not choices or not isinstance(choices[0], dict):
            raise AIError("翻译服务返回的数据缺少译文。")

        first = choices[0]
        message = first.get("message")
        text = message.get("content") if isinstance(message, dict) else first.get("text")
        if text is not None and not isinstance(text, str):
            raise AIError("翻译服务返回的译文格式不正确。")

        usage = Usage()
        metrics = obj.get("usage")
        if isinstance(metrics, dict):
            for name in ("prompt_tokens", "completion_tokens", "total_tokens"):
                try:
                    setattr(usage, name, max(0, int(metrics.get(name) or 0)))
                except (TypeError, ValueError, OverflowError):
                    continue
        if not usage.total_tokens:
            usage.total_tokens = usage.prompt_tokens + usage.completion_tokens
        model = obj.get("model")
        finish_reason = first.get("finish_reason")
        return ChatResult(text=text or "", usage=usage, model=model if isinstance(model, str) else "",
                          elapsed=elapsed, finish_reason=finish_reason if isinstance(finish_reason, str) else "")


def strip_code_fence(text: str) -> str:
    """去掉模型爱加的 ```json ... ``` 包裹。"""
    t = text.strip()
    if not t.startswith("```"):
        return t
    lines = t.splitlines()
    if len(lines) >= 2 and lines[0].startswith("```"):
        lines = lines[1:]
    if lines and lines[-1].strip().startswith("```"):
        lines = lines[:-1]
    return "\n".join(lines).strip()
