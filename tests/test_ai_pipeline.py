"""AI 翻译管线测试：闸门 / 解析 / 缓存 / 预算 / 重试（全部离线，用假客户端）。"""
import io
import json
import os
import sys
import tempfile
import unittest
from unittest.mock import patch
from urllib.error import HTTPError
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))

from core.ai.client import AIError, ChatClient, ChatResult, Usage  # noqa: E402
from core.ai.gates import (  # noqa: E402
    GLOSSARY_FIXED, OK, REJECTED, SHORTENED, UNTRANSLATED,
    check_blacklist, check_encoding, check_length, check_untranslated,
    gates_from_text, parse_response, run_gates,
)
from core.ai.pipeline import (  # noqa: E402
    BudgetExceeded, Cache, Cancelled, Translator, estimate_cost,
)
from core.ai.prompt import PROMPT_VERSION, build_messages  # noqa: E402
from core.ai.providers import AIConfig  # noqa: E402
from core.encoder import WORLD_UTF8  # noqa: E402


class FakeClient:
    """假客户端：按预设返回，记录调用次数。"""

    def __init__(self, payloads, *, usage=None):
        self.payloads = list(payloads)
        self.calls = 0
        self.requested = []
        self.usage = usage or Usage(prompt_tokens=100, completion_tokens=50, total_tokens=150)

    def chat(self, messages, *, max_tokens=2048):
        self.calls += 1
        self.requested.append([item["en"] for item in json.loads(messages[-1]["content"])["items"]])
        if self.calls <= len(self.payloads):
            text = self.payloads[self.calls - 1]
        else:
            text = self.payloads[-1]
        if isinstance(text, Exception):
            raise text
        if isinstance(text, ChatResult):
            return text
        return ChatResult(text=text, usage=self.usage, model="fake")


def _json(items):
    return json.dumps(items, ensure_ascii=False)


class TestClient(unittest.TestCase):
    def test_http_balance_error_hides_the_response_and_key(self):
        client = ChatClient(AIConfig(provider="ollama", api_key="qakey"))
        error = HTTPError("http://localhost", 402, "private HTTP reason", {},
                          io.BytesIO(b"qakey and provider-request-id"))
        with patch("core.ai.client.urllib.request.urlopen", side_effect=error):
            with self.assertRaises(AIError) as raised:
                client.chat([])
        self.assertEqual(raised.exception.status, 402)
        self.assertFalse(raised.exception.retryable)
        self.assertIn("余额不足", str(raised.exception))
        self.assertNotIn("private", str(raised.exception))
        self.assertNotIn("provider-request-id", str(raised.exception))

    def test_bad_response_shapes_do_not_echo_remote_text(self):
        client = ChatClient(AIConfig(provider="ollama"))
        for body in (b"private diagnostic text",
                     b'{"error":{"message":"private diagnostic text"}}',
                     b'["private diagnostic text"]',
                     b'{"choices":[{"message":{"content":["private diagnostic text"]}}]}'):
            with self.subTest(body=body), patch("core.ai.client.urllib.request.urlopen", return_value=io.BytesIO(body)):
                with self.assertRaises(AIError) as raised:
                    client.chat([])
                self.assertNotIn("private diagnostic text", str(raised.exception))

    def test_reports_provider_output_limit(self):
        client = ChatClient(AIConfig(provider="ollama"))
        body = b'{"choices":[{"message":{"content":"partial output"},"finish_reason":"length"}]}'
        with patch("core.ai.client.urllib.request.urlopen", return_value=io.BytesIO(body)):
            result = client.chat([])
        self.assertEqual(result.text, "partial output")
        self.assertEqual(result.finish_reason, "length")


class TestParse(unittest.TestCase):
    def test_plain_array(self):
        items, err = parse_response(_json([{"en": "A", "zh": "甲"}]))
        self.assertEqual(err, "")
        self.assertEqual(items, [{"en": "A", "zh": "甲"}])

    def test_code_fence(self):
        fence = chr(96) * 3
        text = fence + "json\n" + _json([{"en": "A", "zh": "甲"}]) + "\n" + fence
        items, err = parse_response(text)
        self.assertEqual(err, "")
        self.assertEqual(len(items), 1)

    def test_extra_prose(self):
        text = "好的，结果如下：\n" + _json([{"en": "A", "zh": "甲"}]) + "\n希望有帮助"
        items, err = parse_response(text)
        self.assertEqual(len(items), 1)

    def test_entries_wrapper(self):
        text = _json({"entries": [{"en": "A", "zh": "甲"}]})
        items, err = parse_response(text)
        self.assertEqual(len(items), 1)

    def test_single_object(self):
        items, _ = parse_response(_json({"en": "A", "zh": "甲"}))
        self.assertEqual(len(items), 1)

    def test_garbage(self):
        items, err = parse_response("抱歉我无法完成")
        self.assertEqual(items, [])
        self.assertTrue(err)

    def test_alias_keys(self):
        items, _ = parse_response(_json([{"english": "A", "chinese": "甲"}]))
        self.assertEqual(items[0]["en"], "A")


class TestGates(unittest.TestCase):
    def test_encoding_rejects_control(self):
        self.assertFalse(check_encoding("坏\x01字")[0])
        self.assertFalse(check_encoding("替换\ufffd")[0])
        self.assertFalse(check_encoding("")[0])
        self.assertTrue(check_encoding("正常")[0])

    def test_encoding_rejects_emoji(self):
        self.assertFalse(check_encoding("发光\U0001F600")[0])

    def test_blacklist(self):
        hit, _ = check_blacklist("Fog Color", "牙齿颜色")
        self.assertTrue(hit)
        self.assertFalse(check_blacklist("Right", "右侧")[0])

    def test_historical_suggestions_do_not_block_other_meanings(self):
        raw = [{"en": "Quality", "zh": "质量"}, {"en": "Right", "zh": "正确"},
               {"en": "Spacing", "zh": "空格"}, {"en": "Glow", "zh": "发光"},
               {"en": "Left|Right", "zh": "左|右"}]
        report = run_gates(raw, world=None)
        self.assertEqual([d.used_zh for d in report.accepted], [d["zh"] for d in raw])
        self.assertEqual(run_gates([{"en": "Left|Right", "zh": "左|正确"}], world=None).rejected, 1)

    def test_recognized_short_control_is_not_padded_but_descriptive_terms_are(self):
        raw = [{"en": "Source", "zh": "源"}, {"en": "In", "zh": "入"},
               {"en": "Source Layer", "zh": "源"}, {"en": "BCC DeGrain", "zh": "BC"},
               {"en": "Source?", "zh": "源"}]
        contexts = {row["en"]: {"kind": "enum" if row["en"] == "In" else "param",
                    "effect": "FX", "parameter": "ID-" + str(i)} for i, row in enumerate(raw)}
        report = run_gates(raw, world=None, contexts=contexts)
        self.assertEqual([d.used_zh for d in report.accepted], ["源", "入"])
        self.assertEqual(report.rejected, 3)

    def test_strict_glossary_is_considered_first_and_safety_applies_to_final_value(self):
        raw = [{"en": "Quality", "zh": "质"}, {"en": "Off||On", "zh": "关||开"},
               {"en": "Source", "zh": "来源"}, {"en": "Range", "zh": "范围"}]
        glossary = {"Quality": {"zh": "质量", "strict": True},
                    "Off||On": {"zh": "关|开", "strict": True},
                    "Source": {"zh": "替换\ufffd", "strict": True},
                    "Range": {"zh": "额" * 201, "strict": True}}
        report = run_gates(raw, world=None, glossary=glossary)
        self.assertEqual([d.used_zh for d in report.accepted], ["质量"])
        self.assertEqual((report.glossary_fixed, report.rejected), (1, 3))

    def test_untranslated(self):
        self.assertTrue(check_untranslated("Glow", "Glow"))
        self.assertTrue(check_untranslated("Glow", "glow "))
        self.assertFalse(check_untranslated("Glow", "发光"))

    def test_length_ok(self):
        st, used, _ = check_length("Amount", "数量", WORLD_UTF8)
        self.assertEqual(st, OK)
        self.assertEqual(used, "数量")

    def test_length_shortened(self):
        st, used, why = check_length("Hue", "色相", WORLD_UTF8)
        self.assertIn(st, (SHORTENED, REJECTED))

    def test_length_unencodable(self):
        st, _, _ = check_length("Copyright", "版权\u2122", "ansi")
        self.assertEqual(st, REJECTED)

    def test_run_gates_mixed(self):
        raw = [
            {"en": "Amount", "zh": "数量"},
            {"en": "Fog Color", "zh": "牙齿颜色"},  # 无论上下文都错
            {"en": "Glow", "zh": "Glow"},           # 未译
            {"en": "Bad", "zh": "坏\x01"},          # 控制字符
        ]
        rep = run_gates(raw, world=WORLD_UTF8)
        self.assertEqual(rep.total, 4)
        self.assertEqual(rep.ok, 1)
        self.assertEqual(rep.rejected, 2)
        self.assertEqual(rep.untranslated, 1)
        self.assertIn("通过 1", rep.summary())

    def test_glossary_strict_fixes(self):
        gl = {"Matte": {"zh": "遮罩", "strict": True}}
        rep = run_gates([{"en": "Matte", "zh": "蒙版"}], glossary=gl, world=None)
        self.assertEqual(rep.glossary_fixed, 1)
        self.assertEqual(rep.entries[0].zh, "遮罩")

    def test_glossary_nonstrict_ignored(self):
        gl = {"Matte": {"zh": "遮罩", "strict": False}}
        rep = run_gates([{"en": "Matte", "zh": "蒙版"}], glossary=gl)
        self.assertEqual(rep.glossary_fixed, 0)
        self.assertEqual(rep.entries[0].zh, "蒙版")

    def test_pipe_menu_keeps_all_options_and_technical_labels(self):
        raw = [
            {"en": "Normal|Lighten|Multiply|Screen|Difference|Add",
             "zh": "正常|变亮|相乘|滤色|差值|相加"},
            {"en": "None|Luma|Alpha", "zh": "无|亮度|Alpha"},
            {"en": "Off||On", "zh": "关||开"},
            {"en": "Off||On", "zh": "关|开"},
            {"en": "Off||On", "zh": "|关|开"},
            {"en": "Normal|Screen|Add", "zh": "正常|滤色|Add"},
            {"en": "Ease In", "zh": "Ease 入"},
        ]
        report = run_gates(raw, world=None)
        self.assertEqual([e.used_zh for e in report.accepted], [i["zh"] for i in raw[:3]])
        self.assertEqual(report.rejected, 4)

    def test_gates_from_text_parse_error(self):
        rep = gates_from_text("完全不是 JSON")
        self.assertTrue(rep.parse_error)
        self.assertEqual(rep.total, 0)


class TestPrompt(unittest.TestCase):
    def test_has_fewshot(self):
        name = "S_MathOps"
        context = {"kind": "effect", "plugin": "Sapphire", "gbk_bytes": 9}
        msgs = build_messages([name], contexts={name: context})
        self.assertEqual([m["role"] for m in msgs], ["system", "user", "assistant", "user"])
        example = json.loads(msgs[1]["content"])["items"]
        reply = json.loads(msgs[2]["content"])
        self.assertEqual([i["en"] for i in reply], [i["en"] for i in example])
        self.assertIn({"en": "S_Glow", "zh": "S_辉光"}, reply)
        self.assertEqual(json.loads(msgs[-1]["content"])["items"], [{"en": name, **context}])

    def test_glossary_injected(self):
        msgs = build_messages(["Matte|Alpha", "BCC+Swish Glow"], glossary={
            "Matte": {"zh": "遮罩", "strict": True},
            "Alpha": {"zh": "Alpha"},
            "BCC Swish Pan OBSOLETE": {"zh": "BCC 甩镜 OBSOLETE"},
            "BCC Particles": {"zh": "BCC 粒子"},
        })
        glossary = json.loads(msgs[-1]["content"])["glossary"]
        self.assertEqual(glossary["required"], {"Matte": "遮罩"})
        self.assertEqual(glossary["exact"], {"Alpha": "Alpha"})
        self.assertEqual(glossary["related"], {"BCC Swish Pan OBSOLETE": "BCC 甩镜 OBSOLETE"})

    def test_glossary_limited(self):
        gl = {"W%d" % i: {"zh": "词%d" % i} for i in range(200)}
        names = ["W%d" % i for i in range(200)]
        msgs = build_messages(names, glossary=gl)
        glossary = json.loads(msgs[-1]["content"])["glossary"]
        self.assertEqual(sum(map(len, glossary.values())), 40)

    def test_prompt_version_exists(self):
        self.assertTrue(PROMPT_VERSION)


class TestCache(unittest.TestCase):
    def test_key_stable(self):
        a = Cache.key("Glow", "p", "g1", "m")
        b = Cache.key("Glow", "p", "g1", "m")
        self.assertEqual(a, b)

    def test_key_changes_with_inputs(self):
        base = Cache.key("Glow", "p", "g1", "m")
        self.assertNotEqual(base, Cache.key("Glow2", "p", "g1", "m"))
        self.assertNotEqual(base, Cache.key("Glow", "p2", "g1", "m"))
        self.assertNotEqual(base, Cache.key("Glow", "p", "g2", "m"))
        self.assertNotEqual(base, Cache.key("Glow", "p", "g1", "m2"))

    def test_roundtrip_disk(self):
        p = os.path.join(tempfile.mkdtemp(), "c.json")
        c = Cache(p)
        c.put("k1", "值1")
        c.flush()
        c2 = Cache(p)
        self.assertEqual(c2.get("k1"), "值1")


class TestCost(unittest.TestCase):
    def test_known_model(self):
        c = estimate_cost("deepseek-chat", 1_000_000, 1_000_000)
        self.assertGreater(c, 0)
        self.assertLess(c, 1.0)

    def test_unknown_model_uses_default(self):
        self.assertGreater(estimate_cost("whatever", 1000, 1000), 0)


class TestTranslator(unittest.TestCase):
    def _config(self, **kw):
        base = dict(provider="deepseek", api_key="k", batch_size=2, budget_usd=10.0)
        base.update(kw)
        return AIConfig(**base)

    def test_only_rejected_short_control_is_retried_and_passed_rows_are_cached(self):
        from unittest.mock import Mock

        owner = {"kind": "param", "effect": "Unlisted effect", "parameter": "src"}
        first = ChatResult(text=_json([{"en": "Source Layer", "zh": "源"}, {"en": "Radius", "zh": "半径"}]),
                           usage=Usage())
        second = ChatResult(text=_json([{"en": "Source Layer", "zh": "来源图层"}]), usage=Usage())
        client = Mock()
        client.chat.side_effect = [first, second]
        t = Translator(self._config(), client=client, cache=Cache())
        result = t.translate(["Source Layer", "Radius"], contexts={"Source Layer": owner})
        self.assertEqual(result.progress.done, 2)
        self.assertEqual(result.progress.rejected, 0)
        self.assertEqual({item.en: item.used_zh for item in result.accepted_entries},
                         {"Source Layer": "来源图层", "Radius": "半径"})
        retry = json.loads(client.chat.call_args.args[0][-1]["content"])
        self.assertEqual(retry["items"], [{"en": "Source Layer", **owner, "repair_short": True}])
        self.assertEqual(t.translate(["Source Layer", "Radius"], contexts={"Source Layer": owner}).cache_hits, 2)
        self.assertEqual(client.chat.call_count, 2)

    def test_batches_and_accepts(self):
        # 英文名要够长，UTF-8 下才放得下中文（3 字节/汉字）
        payload = _json([
            {"en": "Amount", "zh": "数量"},
            {"en": "Radius", "zh": "半径"},
            {"en": "Threshold", "zh": "阈值"},
            {"en": "Intensity", "zh": "强度"},
        ])
        client = FakeClient([payload])
        t = Translator(self._config(batch_size=10), client=client, cache=Cache())
        res = t.translate(["Amount", "Radius", "Threshold", "Intensity"])
        self.assertEqual(client.calls, 1)
        self.assertEqual(res.progress.done, 4)
        self.assertEqual(res.progress.accepted, 4)

    def test_batches_split(self):
        """3 条 / batch_size=2 -> 2 批。

        ★ 2026-10-23：加了「条数校验 + 重试」后要小心：
          原测试让模型每次都只返回 1 条，而第 1 批有 2 条 ->
          条数不符触发重试 -> 总调用变 3 次。这不是 bug，是新保护。

          所以改成：payload 按批次给足条数（第 1 批 2 条、第 2 批 1 条），
          这个测试只验证「分批是否正确」，重试另由
          test_count_mismatch_retries 覆盖。
        """
        p1 = _json([{"en": "Amount", "zh": "数量"},
                    {"en": "Radius", "zh": "半径"}])
        p2 = _json([{"en": "Threshold", "zh": "阈值"}])
        client = FakeClient([p1, p2])
        t = Translator(self._config(batch_size=2), client=client, cache=Cache())
        res = t.translate(["Amount", "Radius", "Threshold"])
        self.assertEqual(client.calls, 2)
        self.assertEqual(len(res.accepted_entries), 3)
        self.assertEqual(res.errors, [])

    def test_count_mismatch_retries(self):
        """模型漏条时必须自动重试一次（2026-10-23 治本改造）。"""
        bad = _json([{"en": "Amount", "zh": "数量"}])              # 只给 1/2 条
        good = _json([{"en": "Amount", "zh": "幅度"},
                      {"en": "Radius", "zh": "半径"}])
        client = FakeClient([bad, good])
        t = Translator(self._config(batch_size=2), client=client, cache=Cache())
        res = t.translate(["Amount", "Radius"])
        self.assertEqual(client.requested, [["Amount", "Radius"], ["Radius"]])
        self.assertEqual([entry.zh for entry in res.accepted_entries], ["数量", "半径"])
        self.assertEqual(res.pending, {})

    def test_equal_length_with_duplicate_or_changed_keys_is_retried(self):
        duplicate = _json([{"en": "Amount", "zh": "数量"}, {"en": "Amount", "zh": "半径"}])
        renamed = _json([{"en": "Amount", "zh": "数量"}, {"en": "radius", "zh": "半径"}])
        fixed = _json([{"en": "Radius", "zh": "半径"}, {"en": "Amount", "zh": "数量"}])
        for first, second, expected in (
            (duplicate, fixed, ["Amount", "Radius"]), (renamed, renamed, ["Amount"]),
        ):
            with self.subTest(expected=expected):
                client = FakeClient([first, second])
                t = Translator(self._config(), client=client, cache=Cache())
                result = t.translate(["Amount", "Radius"])
                self.assertEqual(client.calls, 2)
                self.assertEqual([e.en for e in result.accepted_entries], expected)
                self.assertEqual(bool(result.errors), len(expected) != 2)
                self.assertEqual(set(result.pending), {"Amount", "Radius"} - set(expected))

    def test_partial_success_is_kept_when_retry_has_insufficient_balance(self):
        client = FakeClient([
            _json([{"en": "Amount", "zh": "数量"}]),
            AIError("insufficient funds: qakey", status=402),
        ])
        with tempfile.TemporaryDirectory() as root:
            path = str(Path(root) / "ai-cache.json")
            translator = Translator(self._config(api_key="qakey"), client=client, cache=Cache(path))
            result = translator.translate(["Amount", "Radius", "Threshold", "Opacity"])
            self.assertEqual(len(Cache(path)), 1)
        self.assertEqual(client.requested, [["Amount", "Radius"], ["Radius"]])
        self.assertEqual([entry.en for entry in result.accepted_entries], ["Amount"])
        self.assertEqual(result.progress.done, 1)
        self.assertEqual(result.blocking_status, 402)
        self.assertEqual(set(result.pending), {"Radius", "Threshold", "Opacity"})
        self.assertIn("余额不足", result.pending["Radius"])
        self.assertTrue(result.pending["Threshold"].startswith("尚未发送"))
        self.assertNotIn("qakey", result.errors[0])

    def test_bad_format_keeps_all_missing_names_and_next_batch_continues(self):
        client = FakeClient([
            "provider returned private debugging information",
            "still malformed",
            _json([{"en": "Threshold", "zh": "阈值"}]),
        ])
        result = Translator(self._config(), client=client).translate(["Amount", "Radius", "Threshold"])
        self.assertEqual(client.requested, [["Amount", "Radius"], ["Amount", "Radius"], ["Threshold"]])
        self.assertEqual([entry.en for entry in result.accepted_entries], ["Threshold"])
        self.assertEqual(result.progress.done, 1)
        self.assertEqual(result.blocking_status, 0)
        self.assertEqual(set(result.pending), {"Amount", "Radius"})
        self.assertIn("格式不正确", result.pending["Amount"])
        self.assertNotIn("private debugging", result.errors[0])

    def test_failed_batch_retains_reason_and_next_batch_continues(self):
        client = FakeClient([
            AIError("provider debugging data", status=503),
            _json([{"en": "Threshold", "zh": "阈值"}]),
        ])
        result = Translator(self._config(), client=client).translate(["Amount", "Radius", "Threshold"])
        self.assertEqual(client.requested, [["Amount", "Radius"], ["Threshold"]])
        self.assertEqual([entry.en for entry in result.accepted_entries], ["Threshold"])
        self.assertEqual(result.blocking_status, 0)
        self.assertEqual(set(result.pending), {"Amount", "Radius"})
        self.assertIn("HTTP 503", result.pending["Radius"])
        self.assertNotIn("provider debugging", result.errors[0])

    def test_truncated_batch_keeps_returned_names_and_reflows_smaller_requests(self):
        client = FakeClient([
            ChatResult(text=_json([{"en": "Amount", "zh": "数量"}]), finish_reason="length"),
            _json([{"en": "Radius", "zh": "半径"}, {"en": "Threshold", "zh": "阈值"}]),
            _json([{"en": "Opacity", "zh": "不透明度"}]),
            _json([{"en": "Intensity", "zh": "强度"}, {"en": "Contrast", "zh": "对比度"}]),
            _json([{"en": "Brightness", "zh": "亮度"}, {"en": "Luminance", "zh": "辉度"}]),
        ])
        names = ["Amount", "Radius", "Threshold", "Opacity", "Intensity", "Contrast", "Brightness", "Luminance"]
        result = Translator(self._config(batch_size=4), client=client).translate(names)
        self.assertEqual(client.requested, [
            names[:4], ["Radius", "Threshold"], ["Opacity"], names[4:6], names[6:],
        ])
        self.assertEqual([entry.en for entry in result.accepted_entries], names)
        self.assertEqual(result.progress.done, len(names))
        self.assertEqual(result.pending, {})

    def test_output_limit_does_not_retry_any_name_more_than_once(self):
        client = FakeClient([ChatResult(text="truncated", finish_reason="length")])
        names = ["Amount", "Radius", "Threshold", "Opacity"]
        result = Translator(self._config(batch_size=4), client=client).translate(names)
        self.assertEqual(client.requested, [names, names[:2], names[2:]])
        self.assertEqual(set(result.pending), set(names))
        self.assertTrue(all("输出达到上限" in item for item in result.pending.values()))

    def test_balance_error_distinguishes_unsent_rows_from_queued_retries(self):
        client = FakeClient([ChatResult(text="truncated", finish_reason="length"),
                             AIError("", status=402)])
        names = ["Amount", "Radius", "Threshold", "Opacity", "Intensity"]
        result = Translator(self._config(batch_size=4), client=client).translate(names)
        self.assertEqual(client.requested, [names[:4], names[:2]])
        self.assertEqual(set(result.pending), set(names))
        self.assertTrue(result.pending["Threshold"].startswith("尚未重试"))
        self.assertTrue(result.pending["Intensity"].startswith("尚未发送"))
        self.assertEqual(result.blocking_status, 402)

    def test_short_name_rejected_by_length_gate(self):
        payload = _json([{"en": "Blur", "zh": "模糊"}])
        client = FakeClient([payload])
        t = Translator(self._config(batch_size=10), client=client, cache=Cache(), world=WORLD_UTF8)
        res = t.translate(["Blur"])
        self.assertEqual(res.progress.rejected, 1)
        self.assertEqual(res.progress.accepted, 0)

    def test_default_pipeline_preserves_full_translations_in_draft_and_cache(self):
        payload = _json([{"en": "Opacity", "zh": "不透明度"}, {"en": "Blur", "zh": "模糊"}])
        client = FakeClient([payload])
        t = Translator(self._config(), client=client, cache=Cache())
        for _ in range(2):
            result = t.translate(["Opacity", "Blur"])
            self.assertEqual([e.used_zh for e in result.accepted_entries], ["不透明度", "模糊"])
            self.assertEqual(result.progress.shortened, 0)
            self.assertEqual(result.progress.rejected, 0)
        self.assertEqual(client.calls, 1)

    def test_short_dropdown_translation_is_accepted_in_results_and_cache(self):
        client = FakeClient([_json([{"en": "No", "zh": "无"}])])
        translator = Translator(self._config(), client=client, cache=Cache())
        owners = {"No": {"kind": "enum", "effect": "S_Shake", "parameter": "S_Shake-0057"}}
        for cache_hits in (0, 1):
            result = translator.translate(["No"], contexts=owners)
            self.assertEqual([item.used_zh for item in result.accepted_entries], ["无"])
            self.assertEqual(result.cache_hits, cache_hits)
        self.assertEqual(client.calls, 1)

        for kind, zh in (("param", "无"), ("enum", "左")):
            with self.subTest(kind=kind, translation=zh):
                context = {"No": {**owners["No"], "kind": kind}}
                client = FakeClient([_json([{"en": "No", "zh": zh}])] * 2)
                translator = Translator(self._config(), client=client, cache=Cache())
                result = translator.translate(["No"], contexts=context)
                self.assertEqual(result.progress.rejected, 1)
                self.assertEqual(result.accepted_entries, [])

    def test_screenshot_single_character_choices_are_saved_and_reused(self):
        choices = {"Left": "左", "Right": "右", "Points": "点"}
        owner = {"kind": "enum", "effect": "BCC Particle Array 3D", "parameter": "Array"}
        client = FakeClient([_json([{"en": en, "zh": zh} for en, zh in choices.items()])])
        translator = Translator(self._config(batch_size=3), client=client, cache=Cache())
        for cache_hits in (0, len(choices)):
            result = translator.translate(list(choices), contexts={en: owner for en in choices})
            self.assertEqual({item.en: item.used_zh for item in result.accepted_entries}, choices)
            self.assertEqual(result.cache_hits, cache_hits)
        self.assertEqual(client.calls, 1)
        for en, zh, kind in (("Left", "右", "enum"), ("Left", "左", "param"),
                             ("BCC DeGrain OBS", "BC", "enum")):
            with self.subTest(en=en, zh=zh, kind=kind):
                result = run_gates([{"en": en, "zh": zh}], world=None,
                                   contexts={en: dict(owner, kind=kind)})
                self.assertEqual(result.rejected, 1)

    def test_legacy_short_translation_cache_is_not_reused(self):
        from unittest.mock import patch

        cache = Cache()
        payload = _json([{"en": "Opacity", "zh": "不透明度"}])
        client = FakeClient([payload])
        t = Translator(self._config(), client=client, cache=cache)
        with patch("core.ai.pipeline.PROMPT_VERSION", "p5"):
            old_key = Cache.key("Opacity", "", t._glossary_version(), t.config.model)
        cache.put(old_key, "不透明")
        result = t.translate(["Opacity"])
        self.assertEqual(client.calls, 1)
        self.assertEqual(result.cache_hits, 0)
        self.assertEqual(result.accepted_entries[0].used_zh, "不透明度")

    def test_cache_prevents_second_call(self):
        payload = _json([{"en": "Amount", "zh": "数量"}])
        cache = Cache()
        client = FakeClient([payload])
        t = Translator(self._config(batch_size=10), client=client, cache=cache)
        t.translate(["Amount"])
        self.assertEqual(client.calls, 1)
        t2 = Translator(self._config(batch_size=10), client=client, cache=cache)
        res2 = t2.translate(["Amount"])
        self.assertEqual(client.calls, 1)          # 没再请求
        self.assertEqual(res2.cache_hits, 1)

    def test_legacy_cache_rejected_by_gates_is_retried(self):
        client = FakeClient([_json([{"en": "Amount", "zh": "数量"}, {"en": "Radius", "zh": "半径"}])])
        cache = Cache()
        translator = Translator(self._config(), client=client, cache=cache)
        amount = Cache.key("Amount", "", translator._glossary_version(), translator.config.model)
        radius = Cache.key("Radius", "", translator._glossary_version(), translator.config.model)
        cache.put(amount, "Amount")
        cache.put(radius, None)
        result = translator.translate(["Amount", "Radius"])
        self.assertEqual(client.requested, [["Amount", "Radius"]])
        self.assertEqual(result.cache_hits, 0)
        self.assertEqual(result.progress.untranslated, 0)
        self.assertEqual([entry.zh for entry in result.accepted_entries], ["数量", "半径"])
        self.assertEqual(cache.get(amount), "数量")
        self.assertEqual(cache.get(radius), "半径")

    def test_same_english_in_different_contexts_does_not_share_cache(self):
        client = FakeClient([
            _json([{"en": "Screen", "zh": "屏幕"}]),
            _json([{"en": "Screen", "zh": "滤色"}]),
        ])
        t = Translator(self._config(), client=client, cache=Cache())
        for kind, effect, expected in (
            ("param", "Display", "屏幕"), ("enum", "Blend Mode", "滤色"),
            ("enum", "Blend Mode", "滤色"),
        ):
            result = t.translate(["Screen"], effect=effect, contexts={"Screen": {"kind": kind}})
            self.assertEqual(result.accepted_entries[0].zh, expected)
        self.assertEqual(client.calls, 2)

    def test_budget_exceeded(self):
        payload = _json([{"en": "Amount", "zh": "数量"}])
        usage = Usage(prompt_tokens=10_000_000, completion_tokens=10_000_000, total_tokens=20_000_000)
        client = FakeClient([payload], usage=usage)
        t = Translator(self._config(budget_usd=0.001, batch_size=1), client=client, cache=Cache())
        with self.assertRaises(BudgetExceeded):
            t.translate(["Amount", "Blur"])

    def test_budget_interrupt_preserves_and_flushes_already_paid_results(self):
        client = FakeClient([
            _json([{"en": "Amount", "zh": "数量"}]),
            ChatResult(text=_json([{"en": "Radius", "zh": "半径"}]), usage=Usage(prompt_tokens=10_000_000)),
        ])
        with tempfile.TemporaryDirectory() as root:
            path = str(Path(root) / "ai-cache.json")
            translator = Translator(self._config(budget_usd=0.001, batch_size=1), client=client, cache=Cache(path))
            with self.assertRaises(BudgetExceeded) as raised:
                translator.translate(["Amount", "Radius", "Threshold"])
            self.assertEqual(len(Cache(path)), 2)
        result = raised.exception.result
        self.assertEqual(client.requested, [["Amount"], ["Radius"]])
        self.assertEqual([entry.zh for entry in result.accepted_entries], ["数量", "半径"])
        self.assertEqual(set(result.pending), {"Threshold"})
        self.assertIn("预算上限", result.pending["Threshold"])

    def test_retry_on_retryable(self):
        payload = _json([{"en": "Amount", "zh": "数量"}])
        client = FakeClient([AIError("boom", retryable=True), payload])
        t = Translator(self._config(batch_size=10), client=client, cache=Cache())
        res = t.translate(["Amount"])
        self.assertEqual(client.calls, 2)
        self.assertEqual(len(res.errors), 0)

    def test_no_retry_on_fatal(self):
        client = FakeClient([AIError("bad key", retryable=False)])
        t = Translator(self._config(batch_size=10), client=client, cache=Cache())
        res = t.translate(["A"])
        self.assertEqual(client.calls, 1)
        self.assertEqual(len(res.errors), 1)

    def test_cancel(self):
        client = FakeClient([_json([{"en": "Amount", "zh": "数量"}])])
        t = Translator(self._config(batch_size=1), client=client, cache=Cache())
        t.cancel()
        with self.assertRaises(Cancelled):
            t.translate(["Amount", "Blur"])

    def test_cancel_preserves_completed_batches_and_flushes_cache(self):
        client = FakeClient([_json([{"en": "Amount", "zh": "数量"}])])
        with tempfile.TemporaryDirectory() as root:
            path = str(Path(root) / "ai-cache.json")
            translator = Translator(self._config(batch_size=1), client=client, cache=Cache(path))

            def cancel_after_first_result(progress):
                if progress.accepted:
                    translator.cancel()

            with self.assertRaises(Cancelled) as raised:
                translator.translate(["Amount", "Radius"], on_progress=cancel_after_first_result)
            self.assertEqual(len(Cache(path)), 1)
        self.assertEqual(client.requested, [["Amount"]])
        self.assertEqual([entry.zh for entry in raised.exception.result.accepted_entries], ["数量"])
        self.assertIn("取消", raised.exception.result.pending["Radius"])

    def test_cancel_interrupts_retry_backoff(self):
        client = FakeClient([AIError("temporary issue", retryable=True)])
        translator = Translator(self._config(), client=client)
        chat = client.chat

        def cancel_then_request(messages):
            translator.cancel()
            return chat(messages)

        client.chat = cancel_then_request
        with self.assertRaises(Cancelled) as raised:
            translator.translate(["Amount"])
        self.assertEqual(client.requested, [["Amount"]])
        self.assertIn("取消", raised.exception.result.pending["Amount"])

    def test_progress_callback(self):
        seen = []
        payload = _json([{"en": "Amount", "zh": "数量"}])
        client = FakeClient([payload])
        t = Translator(self._config(batch_size=10), client=client, cache=Cache())
        t.translate(["Amount"], on_progress=seen.append)
        self.assertTrue(seen)
        self.assertEqual(seen[-1].done, 1)

    def test_dedup_names(self):
        payload = _json([{"en": "Amount", "zh": "数量"}])
        client = FakeClient([payload])
        t = Translator(self._config(batch_size=10), client=client, cache=Cache())
        res = t.translate(["Amount", "Amount", "Amount"])
        self.assertEqual(res.progress.total, 1)


if __name__ == "__main__":
    unittest.main(verbosity=2)
