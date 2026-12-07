"""Compare the optional workbench data services with the production Python entry points."""
import json
import os
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
import tempfile
import threading
import unittest
from unittest.mock import patch
import zlib

from core.ai.client import AIError, ChatClient
from core.ai.providers import AIConfig
from core.dictstore import DictStore
from core.enginedict import build_engine_dict, DICT_DAT, DICT_FILE, ENUM_DAT
from core.legacy.writer import decrypt_legacy
from core.panel_localization import jsx_labels, panel_localizer


def backend(name):
    return patch.dict(os.environ, {"AELOC_ENGINE_BACKEND": name})


class RustWorkbenchDataTests(unittest.TestCase):
    def test_shared_engine_payload_and_legacy_dat_format(self):
        entries = {"Opacity": "不透明度", "Scale": "缩放", "A|B": "两个项",
                   "省略": "", "quoted\\name": "控件\t字符😀", "scoped\x1fA": "专属"}
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp, "base.json")
            base.write_text(json.dumps({"Opacity": "旧名", "Seed": "种子"}), encoding="utf-8")
            outcomes = []
            for mode in ("python", "rust"):
                directory = Path(tmp, mode)
                with backend(mode), patch.dict(os.environ, {"AELOC_LEGACY_ENUM_PATH": str(base)}):
                    status = build_engine_dict(entries, str(directory), drop_keys={"Scale"},
                                               effect_scope={"B", "A"}, scoped_in_payload=True)
                outcomes.append((status.payload_sha256, (directory / DICT_FILE).read_bytes(),
                                 zlib.decompress((directory / DICT_DAT).read_bytes()),
                                 zlib.decompress((directory / ENUM_DAT).read_bytes())))
                self.assertEqual(status.enum_entries, 3)
                self.assertEqual(decrypt_legacy((directory / ENUM_DAT).read_bytes()),
                                 {"Opacity": "不透明度", "Seed": "种子", "quoted\\name": "控件\t字符😀"})
            self.assertEqual(*outcomes)

    def test_capture_commits_one_batch_and_failed_publication_preserves_prior_values(self):
        with tempfile.TemporaryDirectory() as tmp:
            snapshots = []
            for mode in ("python", "rust"):
                with self.subTest(mode=mode), backend(mode):
                    store = DictStore()
                    store.set_user({"A": "旧", "B": "保留"})
                    store.set_user({"Keep": "锁定"}, locked=True)
                    path = Path(tmp, mode, "store.json")
                    pairs = [{"en": " A ", "zh": " 第一 "}, {"en": "C", "zh": "新增"},
                             {"en": "A", "zh": "最后"}, {"en": "", "zh": "跳过"}]
                    self.assertEqual(store.save_captured_words(path, pairs), 3)
                    self.assertTrue(store.lookup("A").locked)
                    self.assertEqual(store.lookup("A").zh, "最后")
                    self.assertEqual(DictStore.load(path).snapshot(), store.snapshot())
                    snapshots.append(store.snapshot())
                    revision = store.revision
                    with self.assertRaises(OSError):
                        store.save_captured_words(path / "invalid.json", [{"en": "Bad", "zh": "误存"}])
                    self.assertIsNone(store.lookup("Bad"))
                    self.assertEqual(store.revision, revision)
                    self.assertEqual(DictStore.load(path).snapshot(), snapshots[-1])
            self.assertEqual(*snapshots)

    def test_script_ui_sites_use_character_offsets_and_original_bytes_restore(self):
        source = ('// 中文😀\nvar w = new Window("palette", "Title");\n'
                  '''w.add("group { label: StaticText {text:'Long Label', helpTip:'Press'} }");''')
        with tempfile.TemporaryDirectory() as tmp:
            target = Path(tmp, "sample.jsx")
            original = source.encode("utf-8-sig")
            target.write_bytes(original)
            sites = []
            localizer = panel_localizer.Localizer(panel_localizer.inspect(target), Path(tmp, "profile"))
            for mode in ("python", "rust"):
                with backend(mode):
                    sites.append(jsx_labels.analyse(source))
                    report = localizer.extract()
                    self.assertEqual(report["readMode"], "scan")
                    self.assertIn("Long Label", {row["text"] for row in report["terms"]})
                    self.assertEqual(localizer.extract()["readMode"], "cache")
                    localizer.apply(report, {"Long Label": "标签", "Press": "按下"})
                    changed = target.read_text(encoding="utf-8-sig")
                    self.assertIn("Title", changed)
                    self.assertNotIn("Long Label", changed)
                    localizer.restore()
                    self.assertEqual(target.read_bytes(), original)
            self.assertEqual(*sites)

    def test_cep_extract_ordinary_script_properties_and_exclude_code_strings(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp, "panel")
            (root / "CSXS").mkdir(parents=True)
            (root / "CSXS" / "manifest.xml").write_text(
                '<ExtensionManifest ExtensionBundleId="test.example"><MainPath>index.html</MainPath>'
                '</ExtensionManifest>', encoding="utf-8")
            (root / "index.html").write_text('<html><body><script src="labels.js"></script></body></html>',
                                             encoding="utf-8")
            (root / "labels.js").write_text('// 中文😀\nnode.helpTip = "Hint";\n'
                                            'node.textContent = "Label"; const privateId = "Internal";',
                                            encoding="utf-8")
            localizer = panel_localizer.Localizer(panel_localizer.inspect(root), Path(tmp, "profile"))
            terms = []
            for mode in ("python", "rust"):
                with backend(mode):
                    report = localizer.extract()
                    self.assertEqual(report["readMode"], "scan")
                    terms.append(report["terms"])
            self.assertEqual(*terms)
            self.assertEqual(terms[1], [
                {"text": "Hint", "kind": "tip", "sources": ["labels.js:2"]},
                {"text": "Label", "kind": "text", "sources": ["labels.js:3"]},
            ])

    def test_real_model_transport_success_retry_and_account_errors(self):
        class Service(BaseHTTPRequestHandler):
            def do_POST(self):
                raw = self.rfile.read(int(self.headers["Content-Length"]))
                self.server.observed.append((self.path, json.loads(raw), self.headers.get("Authorization")))
                if self.server.status == 200:
                    response = json.dumps({"choices": [{"message": {"content": "译名"}, "finish_reason": "length"}],
                                           "model": "mock", "usage": {"prompt_tokens": "3", "completion_tokens": 2}})
                else:
                    response = "private service details"
                self.send_response(self.server.status)
                self.end_headers()
                self.wfile.write(response.encode())

            def log_message(self, *args):
                pass

        with ThreadingHTTPServer(("127.0.0.1", 0), Service) as server:
            thread = threading.Thread(target=server.serve_forever, daemon=True)
            thread.start()
            self.addCleanup(thread.join, 5)
            config = AIConfig(provider="custom", model="test", api_key="test-placeholder",
                              base_url=f"http://127.0.0.1:{server.server_port}/v1")
            requests = []
            try:
                for mode in ("python", "rust"):
                    with backend(mode):
                        server.observed = []
                        server.status = 200
                        client = ChatClient(config, timeout=3)
                        outcome = client.chat([{"role": "user", "content": "Shade"}], max_tokens=12)
                        self.assertEqual((outcome.text, outcome.usage.total_tokens, outcome.finish_reason),
                                         ("译名", 5, "length"))
                        for status, retry in [(402, False), (429, True)]:
                            server.status = status
                            with self.assertRaises(AIError) as failure:
                                client.chat([])
                            self.assertEqual((failure.exception.status, failure.exception.retryable), (status, retry))
                            self.assertNotIn(config.api_key, str(failure.exception))
                            self.assertNotIn("private", str(failure.exception))
                        requests.append(server.observed)
                self.assertEqual(*requests)
                self.assertEqual(requests[1][0][0], "/v1/chat/completions")
            finally:
                server.shutdown()
