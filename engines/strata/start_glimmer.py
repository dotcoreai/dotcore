#!/opt/strata/terminal/python/bin/python3 -I
"""Starts one Glimmer model from immutable GGUF files on a keyless Strata server."""

import argparse
import json
import os
import re
import shutil
import subprocess
import sys
from pathlib import Path

DATA = Path("/data")
STRATA = Path("/opt/strata")
COMPONENT_TARGET = "0.1.93-linux-{machine}-cuda-cuda13"
TOKENIZER_FILES = ("tokenizer.json", "vocab.json", "merges.txt", "token_type.json", "chat_template.jinja")


def main() -> None:
    args = parse_args()
    component = STRATA / "components/shapes/glimmer/engine" / COMPONENT_TARGET.format(machine=os.uname().machine)
    engine = component / "strata-glimmer"
    libraries = [str(component), str(component / "lib")]
    tokenizer = prepare_tokenizer(engine, args.model)
    config = write_config(args, engine, libraries, tokenizer)

    os.environ.pop("STRATA_API_KEY", None)
    os.execv(sys.executable, [
        sys.executable, str(STRATA / "terminal/serve/server.py"),
        "--engine", "strata", "--config", str(config), "--host", "0.0.0.0", "--port", "8080",
        "--no-api-key", "--offline",
    ])


def parse_args(argv=None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__, allow_abbrev=False)
    parser.add_argument("--model", type=Path, required=True)
    parser.add_argument("--model-name", required=True)
    parser.add_argument("--context", type=int, required=True)
    parser.add_argument("--parallel", type=int, required=True)
    parser.add_argument("--prefill-chunk", type=int, required=True)
    parser.add_argument("--draft-tokens", type=int, choices=(4, 7, 8, 15), required=True)
    parser.add_argument("--kv", choices=("q8_0", "fp16"), default="q8_0")
    parser.add_argument("--vision", type=Path)
    parser.add_argument("--dflash", type=Path)
    args = parser.parse_args(argv)

    if not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9._-]*", args.model_name):
        parser.error("--model-name takes letters, digits, '.', '_' and '-'")
    for option in ("model", "vision", "dflash"):
        path = getattr(args, option)
        if path is not None and (path.suffix != ".gguf" or not path.is_file()):
            parser.error(f"--{option} {path} is not a GGUF file")
    if not 512 <= args.context <= 1_048_576:
        parser.error("--context must be 512 to 1048576")
    if not 1 <= args.parallel <= 8:
        parser.error("--parallel must be 1 to 8")
    if not 64 <= args.prefill_chunk <= 4096:
        parser.error("--prefill-chunk must be 64 to 4096")
    return args


def prepare_tokenizer(engine: Path, model: Path) -> Path:
    """Exports the model's own tokenizer if its cached copy is incomplete or for another GGUF."""
    tokenizer = DATA / "glimmer-tokenizer"
    marker = tokenizer / ".source"
    stat = model.stat()
    source = f"{model} {stat.st_size} {stat.st_mtime_ns}"
    if (marker.is_file() and marker.read_text() == source
            and all((tokenizer / name).is_file() and (tokenizer / name).stat().st_size
                    for name in TOKENIZER_FILES)):
        return tokenizer

    # Publish the cache marker only after the export finishes and its required files exist.
    if tokenizer.exists():
        shutil.rmtree(tokenizer)
    subprocess.run([engine, "--export-tokenizer", model, tokenizer], check=True)
    for name in TOKENIZER_FILES:
        path = tokenizer / name
        if not path.is_file() or not path.stat().st_size:
            raise RuntimeError(f"Glimmer did not export a nonempty {name}")
    marker.write_text(source)
    return tokenizer


def write_config(args: argparse.Namespace, engine: Path, libraries: list[str], tokenizer: Path) -> Path:
    """Writes the flags for the Glimmer child; the server does not run another draft scheduler."""
    engine_args = [
        "--model", str(args.model), "--ctx", str(args.context), "--parallel", str(args.parallel),
        "--gpus", "1", "--kv", args.kv, "--kv-swa", args.kv, "--elastic", "0",
        "--prefill-chunk", str(args.prefill_chunk), "--suffix", "0", "--cpu-ffn", "0",
    ]
    if args.dflash is not None:
        engine_args += ["--draft", str(args.dflash), "--draft-k", str(args.draft_tokens)]
    if args.vision is not None:
        engine_args += ["--mmproj", str(args.vision), "--vision-mode", "gpu", "--mmproj-ram", "0"]
    config = {
        "exe": str(engine), "args": engine_args, "arch": "muse-glimmer", "family": "glimmer",
        "cwd": str(DATA), "tokenizer": str(tokenizer), "model_name": args.model_name,
        "log": str(DATA / "strata-engine.log"), "lib_dirs": libraries,
        "drafting": "off", "ui_vision_enabled": args.vision is not None,
        "env": {"GLIMMER_KV_RESIDENT": "13"},
    }
    path = DATA / "strata.json"
    temporary = path.with_suffix(".json.tmp")
    temporary.write_text(json.dumps(config, indent=1))
    temporary.replace(path)
    return path


if __name__ == "__main__":
    main()
