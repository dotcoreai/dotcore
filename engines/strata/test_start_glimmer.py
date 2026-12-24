"""Exercises Glimmer's launch configuration and keyless startup without a GPU."""

import contextlib
import importlib.machinery
import importlib.util
import io
import json
import os
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

sys.dont_write_bytecode = True
WRAPPER = sys.argv.pop(1) if len(sys.argv) > 1 else "/usr/local/bin/dotcore-strata-glimmer-start"
LOADER = importlib.machinery.SourceFileLoader("start_glimmer", WRAPPER)
SPEC = importlib.util.spec_from_loader(LOADER.name, LOADER)
START = importlib.util.module_from_spec(SPEC)
LOADER.exec_module(START)


class GlimmerStartTest(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        self.model = self.root / "model.gguf"
        self.model.touch()
        self.draft = self.root / "draft.gguf"
        self.draft.touch()
        self.vision = self.root / "vision.gguf"
        self.vision.touch()
        self.args = ["--model", str(self.model), "--model-name", "glimmer", "--context", "32768",
                     "--parallel", "2", "--prefill-chunk", "1024", "--draft-tokens", "7"]
        self.enterContext(mock.patch.object(START, "DATA", self.root))

    def test_launches_keyless_with_embedded_tokenizer_and_dflash_switch(self):
        for dflash, vision in ((False, False), (True, False), (True, True), (False, True)):
            with self.subTest(dflash=dflash, vision=vision):
                argv = self.args.copy()
                if dflash:
                    argv += ["--dflash", str(self.draft)]
                if vision:
                    argv += ["--vision", str(self.vision), "--kv", "fp16"]
                out = self.root / "glimmer-tokenizer"

                with mock.patch.object(sys, "argv", [WRAPPER, *argv]), \
                        mock.patch.dict(os.environ, {"STRATA_API_KEY": "must not reach the server"}), \
                        mock.patch.object(START.subprocess, "run", side_effect=self.export_tokenizer) as export, \
                        mock.patch.object(os, "execv") as serve:
                    START.main()
                    config = json.loads((self.root / "strata.json").read_text())
                    process_args = serve.call_args.args[1]
                    self.assertNotIn("STRATA_API_KEY", os.environ)
                self.assertEqual(process_args[2:], ["--engine", "strata", "--config", str(self.root / "strata.json"),
                                                   "--host", "0.0.0.0", "--port", "8080", "--no-api-key", "--offline"])
                self.assertEqual(config["tokenizer"], str(out))
                self.assertEqual(config["arch"], "muse-glimmer")
                self.assertEqual(config["drafting"], "off")
                self.assertIs(config["ui_vision_enabled"], vision)
                self.assertEqual(config["env"], {"GLIMMER_KV_RESIDENT": "13"})
                self.assertEqual(Path(config["exe"]).name, "strata-glimmer")
                self.assertEqual(config["args"], [
                    "--model", str(self.model), "--ctx", "32768", "--parallel", "2", "--gpus", "1",
                    "--kv", "fp16" if vision else "q8_0", "--kv-swa", "fp16" if vision else "q8_0",
                    "--elastic", "0", "--prefill-chunk", "1024", "--suffix", "0", "--cpu-ffn", "0",
                ] + (["--draft", str(self.draft), "--draft-k", "7"] if dflash else [])
                  + (["--mmproj", str(self.vision), "--vision-mode", "gpu", "--mmproj-ram", "0"] if vision else []))
                if not dflash and not vision:
                    self.assertEqual(export.call_args.args[0][1:], ["--export-tokenizer", self.model, out])
                else:
                    export.assert_not_called()

    def test_missing_tokenizer_file_rebuilds_cache(self):
        with mock.patch.object(START.subprocess, "run", side_effect=self.export_tokenizer) as export:
            tokenizer = START.prepare_tokenizer(Path("/engine"), self.model)
            (tokenizer / "chat_template.jinja").unlink()
            rebuilt = START.prepare_tokenizer(Path("/engine"), self.model)
        self.assertEqual(tokenizer, rebuilt)
        self.assertEqual((rebuilt / "chat_template.jinja").read_text(), "chat_template.jinja")
        self.assertEqual(export.call_count, 2)

    def test_refuses_unsupported_inputs_before_export(self):
        for args, error in [(["--kv", "fp8"], "invalid choice"),
                            (["--draft-tokens", "10"], "invalid choice"),
                            (["--vision", str(self.root / "missing.gguf")], "is not a GGUF file"),
                            (["--parallel", "0"], "must be 1 to 8"),
                            (["--prefill-chunk", "8192"], "must be 64 to 4096"),
                            (["--expert-vram-mib", "1024"], "unrecognized arguments")]:
            stderr = io.StringIO()
            with self.subTest(args=args), contextlib.redirect_stderr(stderr), self.assertRaises(SystemExit):
                START.parse_args(self.args + args)
            self.assertIn(error, stderr.getvalue())

    def export_tokenizer(self, command, **_kwargs):
        out = command[-1]
        out.mkdir()
        for name in START.TOKENIZER_FILES:
            (out / name).write_text(name)


if __name__ == "__main__":
    unittest.main()
