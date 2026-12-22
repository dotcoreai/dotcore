#!/opt/strata/terminal/python/bin/python3 -I
"""Starts Strata's server for one Dotcore model deployment, without an API key.

Dotcore runs this as the container command. It prepares the model's tokenizer, and its pack when the
model needs one, and Strata's run configuration in the deployment's data folder, then replaces itself
with Strata's server, so the container's init supervises the server directly.

It serves three engine paths. On Strata's main engine, a single GGUF is read in place and drafts with
its own MTP head, and a model with a separate draft layer runs from a pack: split GGUF shards are
packed on first start, keeping their experts in the GGUF, while a ready-made pack is used as it is.
With an Inkling model file, a ready-made pack or a GGUF, Strata's Inkling engine reads it in place,
with the tokenizer built from a separate folder and, when given, the separate DFlash 2 drafter; it
places the experts itself, so the main engine's options don't apply.
"""

import argparse
import json
import os
import re
import shutil
import subprocess
import sys
from pathlib import Path
from typing import NoReturn

DATA = Path("/data")
TERMINAL = Path("/opt/strata/terminal")
MAX_PARALLEL = 8
MAX_MTP = 8
MIB = 1024 * 1024
FIRST_SHARD = re.compile(r".+-00001-of-\d{5}\.gguf")
READY_PACK_OPTIONS = ("pack", "dense_gguf", "lookup_table_gguf", "token_embedding_gguf")
MAIN_ENGINE_OPTIONS = ("draft_layer", "arch", "mtp", "expert_vram_mib", "expert_host_memory_mib", "kv_resident", "unified_memory", *READY_PACK_OPTIONS)
INKLING_OPTIONS = ("tokenizer", "kv", "vision", "dflash")
INKLING_SUFFIXES = (".strata", ".gguf")
INKLING_TOKENIZER_FILES = ("tokenizer.json", "chat_template.jinja")
# The variable upstream's server and engine read the DFlash 2 drafter's path from; without it they
# look beside the model file, which a Hugging Face snapshot doesn't hold.
DFLASH_ENVIRONMENT = "STRATA_INK_DFLASH2"
# KV cache types of the Inkling engine Dotcore offers; the engine's others switch its attention backend.
INKLING_KV_TYPES = ("fp16", "fp8")


def main() -> None:
    args = parse_args()
    if args.inkling is not None:
        model, tokenizer = inkling_files(args)
        engine_args = inkling_engine_args(args, model)
    elif args.draft_layer is None:
        tokenizer = prepare_tokenizer(
            f"{args.model.name} {args.model.stat().st_size}",
            [TERMINAL / "tools" / "strata_tokenizer.py", "--gguf", args.model, "--out", DATA / "tokenizer"],
        )
        engine_args = gguf_engine_args(args)
    else:
        pack, model_args = ready_pack_files(args) if args.pack else split_gguf_files(args.model)
        tokenizer = pack / "tokenizer"
        engine_args = model_args + pack_engine_args(args, pack)
    config = write_config(args, engine_args, tokenizer)

    # An empty key in the environment makes the server refuse to start, and any other value would
    # turn a key on: the deployment is keyless, so none reaches it.
    os.environ.pop("STRATA_API_KEY", None)
    # The server checks the drafter's file in its own environment before it asks the engine for it.
    if args.dflash is not None:
        os.environ[DFLASH_ENVIRONMENT] = str(args.dflash)
    else:
        os.environ.pop(DFLASH_ENVIRONMENT, None)
    server = [
        sys.executable,
        str(TERMINAL / "serve" / "server.py"),
        "--engine", "strata",
        "--config", str(config),
        "--host", "0.0.0.0",
        "--port", str(args.port),
        "--no-api-key",
        "--offline",
    ]
    os.execv(sys.executable, server)


def parse_args() -> argparse.Namespace:
    parser = argparse.ArgumentParser(description="Start Strata's server for one model, without an API key.")
    parser.add_argument("--model", type=Path, required=True, help="the model's GGUF file, or with --draft-layer or --inkling the folder holding the model's files")
    parser.add_argument("--inkling", help="the Inkling model file within --model, a .strata pack or a .gguf; runs Strata's Inkling engine, which takes none of the main engine's draft layer, pack, --arch, --mtp, --unified-memory, --kv-resident or expert options")
    parser.add_argument("--tokenizer", type=Path, help="with --inkling, the folder holding the model's tokenizer.json and chat_template.jinja")
    parser.add_argument("--draft-layer", type=Path, help="the folder holding the model's separate MTP draft layer; runs the model from a pack")
    parser.add_argument("--pack", help="with --draft-layer, the ready-made pack's folder within --model; without it, the GGUF shards in --model are packed")
    parser.add_argument("--dense-gguf", help="with --pack, the GGUF within --model holding the dense weights")
    parser.add_argument("--lookup-table-gguf", help="with --pack, the GGUF within --model holding the per-layer embedding lookup table")
    parser.add_argument("--token-embedding-gguf", help="with --pack, the GGUF within --model holding the token embedding")
    parser.add_argument("--unified-memory", action="store_true", help="with --draft-layer, the GPU shares the host's memory")
    parser.add_argument("--model-name", required=True, help="the model name the API reports")
    parser.add_argument("--arch", help="the model's architecture, as its GGUF names it; needed without --inkling")
    parser.add_argument("--mtp", type=int, help=f"tokens drafted per step with the model's MTP layer, 1 to {MAX_MTP}; needed without --inkling")
    parser.add_argument("--context", type=int, required=True, help="tokens of context per request")
    parser.add_argument("--parallel", type=int, default=1, help=f"requests served at once, 1 to {MAX_PARALLEL}")
    parser.add_argument("--expert-vram-mib", type=int, help="MiB of GPU memory for the model's experts; the rest stay in host memory")
    parser.add_argument("--expert-host-memory-mib", type=int, help="with --draft-layer, MiB of host memory pinned for the experts the GPU doesn't hold; the rest are read from the model's files, all of them with 0")
    parser.add_argument("--kv-resident", type=int, help="with --draft-layer, tokens of each request's context kept in GPU memory, the whole context staying in pinned host memory; the engine raises a smaller count to its floor, and 0 keeps all of it in GPU memory")
    parser.add_argument("--kv", choices=INKLING_KV_TYPES, help=f"with --inkling, the KV cache type; {INKLING_KV_TYPES[0]} when unset")
    parser.add_argument("--vision", type=Path, help="with --inkling, the vision file that lets requests include images")
    parser.add_argument("--dflash", type=Path, help="with --inkling, the DFlash 2 drafter file; drafting is off without it")
    parser.add_argument("--port", type=int, default=8080, help="the port the server listens on")
    args = parser.parse_args()

    if args.inkling is not None:
        if not args.model.is_dir():
            parser.error(f"--model {args.model} is not a folder")
        # Unset options are None, and --unified-memory is False; an option given as 0 still counts.
        if any(getattr(args, option) is not None and getattr(args, option) is not False for option in MAIN_ENGINE_OPTIONS):
            parser.error("--inkling runs Strata's Inkling engine, which takes no --draft-layer, --pack or its GGUF options, --arch, --mtp, --unified-memory, --kv-resident or expert options")
        model = Path(args.inkling)
        if model.is_absolute() or ".." in model.parts or model.suffix not in INKLING_SUFFIXES:
            parser.error(f"--inkling {args.inkling} is not a .strata or .gguf file within --model")
        if args.tokenizer is None:
            parser.error("--inkling needs --tokenizer")
        if not args.tokenizer.is_dir():
            parser.error(f"--tokenizer {args.tokenizer} is not a folder")
        for option in ("vision", "dflash"):
            path = getattr(args, option)
            if path is not None and not path.is_file():
                parser.error(f"--{option} {path} is not a file")
    elif any(getattr(args, option) is not None for option in INKLING_OPTIONS):
        parser.error("--tokenizer, --kv, --vision and --dflash need --inkling")
    elif args.arch is None or args.mtp is None:
        parser.error("--arch and --mtp are needed without --inkling")
    elif args.draft_layer is None:
        if not args.model.is_file():
            parser.error(f"--model {args.model} is not a file")
        if (args.unified_memory or args.expert_host_memory_mib is not None
                or any(getattr(args, option) for option in READY_PACK_OPTIONS)):
            parser.error("--pack, its GGUF options, --unified-memory and --expert-host-memory-mib need --draft-layer")
        if args.kv_resident is not None:
            parser.error("--kv-resident needs --draft-layer")
    else:
        if not args.model.is_dir():
            parser.error(f"--model {args.model} is not a folder")
        if not args.draft_layer.is_dir():
            parser.error(f"--draft-layer {args.draft_layer} is not a folder")
        roles = [getattr(args, option) for option in READY_PACK_OPTIONS]
        if any(roles) and not all(roles):
            parser.error("--pack, --dense-gguf, --lookup-table-gguf and --token-embedding-gguf go together")
        for option, role in zip(READY_PACK_OPTIONS, roles):
            if role and (Path(role).is_absolute() or ".." in Path(role).parts):
                parser.error(f"--{option.replace('_', '-')} {role} is not a path within --model")
    if not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9._-]*", args.model_name):
        parser.error("--model-name takes letters, digits, '.', '_' and '-'")
    if args.arch is not None and not re.fullmatch(r"[a-z0-9_]+", args.arch):
        parser.error("--arch takes lowercase letters, digits and '_'")
    if args.mtp is not None and not 1 <= args.mtp <= MAX_MTP:
        parser.error(f"--mtp must be 1 to {MAX_MTP}")
    if args.context < 1:
        parser.error("--context must be at least 1")
    if not 1 <= args.parallel <= MAX_PARALLEL:
        parser.error(f"--parallel must be 1 to {MAX_PARALLEL}")
    if args.expert_vram_mib is not None and args.expert_vram_mib < 1:
        parser.error("--expert-vram-mib must be at least 1")
    if args.expert_host_memory_mib is not None:
        if args.expert_host_memory_mib < 0:
            parser.error("--expert-host-memory-mib must be at least 0")
        if args.unified_memory:
            parser.error("--expert-host-memory-mib can't be used with --unified-memory, where the GPU's cache already holds the experts in host memory")
    if args.kv_resident is not None:
        if args.kv_resident < 0:
            parser.error("--kv-resident must be at least 0")
        if args.unified_memory:
            parser.error("--kv-resident can't be used with --unified-memory, where the GPU already shares host memory")
    if not 1 <= args.port <= 65535:
        parser.error("--port must be 1 to 65535")
    return args


def prepare_tokenizer(source: str, build: list) -> Path:
    """Returns the deployment's tokenizer folder, running the `build` script to make it when missing or made from another `source`.

    The script writes the folder's files under the data folder's `tokenizer/tokenizer`.
    """
    out = DATA / "tokenizer"
    tokenizer = out / "tokenizer"
    stamp = out / "source"
    if (tokenizer / "vocab.json").is_file() and stamp.is_file() and stamp.read_text() == source:
        return tokenizer

    shutil.rmtree(out, ignore_errors=True)
    subprocess.run([sys.executable, *map(str, build)], check=True)
    stamp.write_text(source)
    return tokenizer


def gguf_engine_args(args: argparse.Namespace) -> list[str]:
    """Returns the engine arguments of the single-GGUF path, which reads the GGUF in place."""
    engine_args = ["--native", str(args.model), "--max-context", str(args.context), "--prefill", "auto", "--mtp", str(args.mtp)]
    if args.expert_vram_mib is not None:
        # The engine takes GiB. A MiB count over 1024 is exactly representable, and repr prints its
        # shortest exact form, so the cap reaching the engine is the MiB asked for, never more.
        engine_args += ["--expert-vram", repr(args.expert_vram_mib / 1024)]
    return engine_args


def inkling_files(args: argparse.Namespace) -> tuple[Path, Path]:
    """Returns the Inkling model file and its tokenizer folder, built from the given tokenizer files.

    The tokenizer comes from the Hugging Face tokenizer and chat template files rather than from the
    model file: a pack's own section needs a zstd module the image's Python lacks.
    """
    model = args.model / args.inkling
    if not model.is_file():
        fail(f"the Inkling model has no {model}")
    tokenizer_json, template = (args.tokenizer / name for name in INKLING_TOKENIZER_FILES)
    for path in (tokenizer_json, template):
        if not path.is_file():
            fail(f"the Inkling tokenizer has no {path}")
    source = " ".join(f"{path.name} {path.stat().st_size}" for path in (tokenizer_json, template))
    tokenizer = prepare_tokenizer(source, [
        TERMINAL / "tools" / "inkling_tokenizer.py",
        "--hf-json", tokenizer_json,
        "--template", template,
        "--out", DATA / "tokenizer" / "tokenizer",
    ])
    return model, tokenizer


def inkling_engine_args(args: argparse.Namespace, model: Path) -> list[str]:
    """Returns the engine arguments of the Inkling path, which reads the pack or GGUF in place.

    The server adds the parallel requests and the drafter itself. The cache takes the chosen type,
    FP16 when unset, which the engine's automatic choice also picks below 16 parallel requests on a
    large GPU. It stays in GPU memory: Dotcore sizes GPU memory only and relies on the engine
    lowering its context at start. The vision file, when given, lets requests include images.
    """
    kv = args.kv or INKLING_KV_TYPES[0]
    vision = ["--vision", str(args.vision)] if args.vision is not None else []
    return ["--native", str(model), "--max-context", str(args.context), "--kv", kv, "--kv-offload", "off", *vision]


def ready_pack_files(args: argparse.Namespace) -> tuple[Path, list[str]]:
    """Returns a ready-made pack's folder and the engine arguments naming it and its GGUF files."""
    pack = args.model / args.pack
    dense = args.model / args.dense_gguf
    for path in (pack / "native_experts.txt", pack / "tokenizer" / "vocab.json", dense,
                 args.model / args.lookup_table_gguf, args.model / args.token_embedding_gguf):
        if not path.is_file():
            fail(f"the ready-made pack has no {path}")
    # The dense GGUF is also the native model: alone, --native would look for a second shard beside it.
    return pack, [
        "--pack", str(pack),
        "--native", str(dense),
        "--native-dense-gguf", str(dense),
        "--ple-gguf", str(args.model / args.lookup_table_gguf),
        "--embd-gguf", str(args.model / args.token_embedding_gguf),
    ]


def split_gguf_files(model: Path) -> tuple[Path, list[str]]:
    """Returns the pack built from the GGUF shards in `model` and the engine arguments naming them.

    The engine finds the other shards beside the first one, and the shard holding the lookup table.
    """
    shards = sorted(path for path in model.rglob("*.gguf") if FIRST_SHARD.fullmatch(path.name))
    if len(shards) != 1:
        fail(f"{model} must hold one set of split GGUF shards, but has {len(shards)} first shards")
    first = shards[0]
    return prepare_pack(first), ["--pack", str(DATA / "pack"), "--native", str(first)]


def prepare_pack(first: Path) -> Path:
    """Returns the pack for the GGUF shards beside `first`, building it when missing or made from other files.

    The pack holds the tokenizer and the dense weights in the form the engine reads; the experts stay
    in the GGUF shards.
    """
    pack = DATA / "pack"
    stamp = DATA / "pack.source"
    shards = sorted(first.parent.glob(first.name.replace("-00001-of-", "-*-of-")))
    source = " ".join(f"{shard.name} {shard.stat().st_size}" for shard in shards)
    # The packer writes the experts table last, so a pack with it and a matching stamp is complete.
    if (pack / "native_experts.txt").is_file() and stamp.is_file() and stamp.read_text() == source:
        return pack

    stamp.unlink(missing_ok=True)
    shutil.rmtree(pack, ignore_errors=True)
    subprocess.run(
        [sys.executable, str(TERMINAL / "tools" / "iq_pack.py"), "--gguf", str(first), "--out", str(pack)],
        check=True,
    )
    stamp.write_text(source)
    return pack


def pack_engine_args(args: argparse.Namespace, pack: Path) -> list[str]:
    """Returns the engine arguments of the pack path after the model's files.

    The lookup table is read from disk as needed rather than locked in host memory. With unified
    memory, the experts are mapped from their files so the GPU's cache holds them without a second
    copy, using upstream's measured settings for that part. Otherwise a host memory budget keeps the
    hottest experts the GPU doesn't hold pinned in host memory and maps the rest from their files.
    """
    cache = "auto" if args.expert_vram_mib is None else str(expert_cache_slots(pack, args.expert_vram_mib))
    engine_args = [
        "--expert-profile", str(TERMINAL / "data" / "expert-profile.bin"),
        "--expert-cache", cache,
        "--prefill", "auto:32768" if args.unified_memory else "auto",
        "--spec", str(args.mtp),
        "--spec-min-p", "0.5",
        "--mtp", str(draft_layer_folder(args.draft_layer)),
        # The draft layer's own token subset may be another language's; the image's is upstream's default.
        "--mtp-draft-vocab", str(TERMINAL / "data" / "draft_vocab.bin"),
        "--max-context", str(args.context),
        "--kv", "int8",
    ]
    if args.unified_memory:
        engine_args += ["--mmap-experts", "--mtp-q4", "all", "--mtp-hnorm", "stream"]
    elif args.expert_host_memory_mib == 0:
        engine_args += ["--mmap-experts"]
    elif args.expert_host_memory_mib is not None:
        # The engine takes GiB; MiB / 1024 is exact, so the budget is the MiB asked for.
        engine_args += ["--resident-budget-gib", repr(args.expert_host_memory_mib / 1024)]
    return engine_args


def expert_cache_slots(pack: Path, cap_mib: int) -> int:
    """Returns the expert cache slots that fit `cap_mib`, at most one per expert of the pack.

    Each slot holds the pack's largest per-layer expert block, as the engine sizes them.
    """
    layers, largest, experts = 0, 0, None
    for line in (pack / "native_experts.txt").read_text().splitlines():
        if line.startswith("#"):
            found = re.search(r"\(n_expert (\d+)", line)
            experts = int(found[1]) if found else experts
        elif line.strip():
            layers += 1
            largest = max(largest, int(line.split()[4]))
    if experts is None or layers == 0 or largest == 0:
        fail(f"{pack / 'native_experts.txt'} names no expert count or expert blocks")
    slots = min(cap_mib * MIB // largest, layers * experts)
    # The engine reads 0 slots as its automatic size.
    if slots == 0:
        fail(f"--expert-vram-mib {cap_mib} holds no expert block of {largest} bytes")
    return slots


def draft_layer_folder(draft_layer: Path) -> Path:
    """Returns the folder within `draft_layer` holding the draft layer's files."""
    folders = sorted(path.parent for path in draft_layer.rglob("dense.txt"))
    if len(folders) != 1:
        fail(f"{draft_layer} must hold one draft layer, but has {len(folders)}")
    for name in ("dense.bin", "experts.bin"):
        if not (folders[0] / name).is_file():
            fail(f"the draft layer in {folders[0]} has no {name}")
    return folders[0]


def write_config(args: argparse.Namespace, engine_args: list[str], tokenizer: Path) -> Path:
    """Writes Strata's run configuration for this launch and returns its path."""
    inkling = args.inkling is not None
    config = {
        "exe": "component:strata-inkling" if inkling else "component:strata-engine",
        "args": engine_args,
        "cwd": str(TERMINAL),
        "tokenizer": str(tokenizer),
        "model_name": args.model_name,
        "arch": "inkling2_loop" if inkling else args.arch,
        "log": str(DATA / "strata-engine.log"),
        "parallel": args.parallel,
    }
    # The server may otherwise pick another drafter by the model's name, or measure whether to draft.
    if inkling:
        config["drafting"] = "dflash2" if args.dflash is not None else "off"
        # A failed start allocation would otherwise be retried with a smaller prefill chunk, hiding an
        # undersized estimate behind slower prefill.
        config["env"] = {"STRATA_INK_OOM_RETRY": "0"}
    elif args.draft_layer is not None:
        config["drafting"] = "mtp"
        if not args.unified_memory:
            # An omitted window means all on the GPU. Mark it explicit so the server's fit cannot
            # silently move cache to host memory that Dotcore has not accounted for.
            config["user_args"] = ["--kv-resident", str(args.kv_resident or 0)]

    path = DATA / "strata.json"
    temporary = path.with_suffix(".json.tmp")
    temporary.write_text(json.dumps(config, indent=1))
    temporary.replace(path)
    return path


def fail(message: str) -> NoReturn:
    """Stops the start with `message`."""
    sys.exit(f"dotcore-strata-start: {message}")


if __name__ == "__main__":
    main()
