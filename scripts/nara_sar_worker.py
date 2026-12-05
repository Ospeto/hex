#!/usr/bin/env python3
# SPDX-License-Identifier: Apache-2.0
# Copyright 2026 Nara contributors / Hex contributors
"""Persistent local Nara SAR sidecar worker for Hex.

Loads the ONNX acoustic model and bilingual 6-gram character language model once
at startup, signals readiness on stdout, and serves offline 16 kHz mono f32 PCM
transcription requests over stdin/stdout until shutdown or EOF.
"""
import argparse
import json
import math
from pathlib import Path
import struct
import sys
import time


EXPECTED_SAR_CONFIG = {
    "checkpoint": "run3-step_6000",
    "sampleRate": 16000,
    "blankId": 0,
    "vocabSize": 9865,
    "beam": 16,
    "topk": 10,
    "alpha": 0.6,
    "beta": 0,
}

MIN_SAMPLES = 400
MAX_SAMPLES = 1800 * 16000


def emit(protocol_out, payload):
    protocol_out.write((json.dumps(payload, ensure_ascii=False) + "\n").encode("utf-8"))
    protocol_out.flush()


def read_exact(stream, size):
    chunks = []
    remaining = size
    while remaining > 0:
        block = stream.read(remaining)
        if not block:
            raise EOFError(f"unexpected EOF reading {size} audio bytes ({remaining} remaining)")
        chunks.append(block)
        remaining -= len(block)
    return b"".join(chunks)


def audio_chunks(samples):
    start = 0
    total = len(samples)
    while start < total:
        end = min(start + 160000, total)
        if end < total:
            limit, quietest = end, math.inf
            for at in range(limit - 32000, limit - 3200 + 1, 320):
                window = samples[at : at + 3200].astype("float64")
                energy = float((window * window).sum())
                if energy < quietest:
                    quietest = energy
                    end = max(start + 128000, at + 1600)
        if total - end < 4000:
            end = total
        yield start, end
        start = end


def normalize_chunk(np, samples):
    values = samples.astype(np.float64)
    values -= values.mean()
    return (values / math.sqrt(float(np.mean(values * values)) + 1e-5)).astype(np.float32)


def top_rows(np, logits):
    # Stable top-k preserves increasing token ID at ties, matching upstream transcribe.py.
    for row in logits:
        ids = np.argsort(-row, kind="stable")[:10]
        yield [(int(index), float(row[index])) for index in ids]


def load_runtime(model_dir: Path, threads: int):
    if not 1 <= threads <= 32:
        raise ValueError("Thread count must be between 1 and 32")

    folder = model_dir.resolve()
    sar_path = folder / "sar.json"
    if not sar_path.is_file():
        raise FileNotFoundError(f"Missing {sar_path}")
    metadata = json.loads(sar_path.read_text(encoding="utf-8"))
    if any(metadata.get(key) != value for key, value in EXPECTED_SAR_CONFIG.items()):
        raise ValueError("Nara SAR sar.json does not match expected run3-step_6000 config")

    acoustic_path = folder / "onnx" / "acoustic.onnx"
    if not acoustic_path.is_file():
        raise FileNotFoundError(f"Missing {acoustic_path}")
    lm_path = folder / "language.lm"
    if not lm_path.is_file():
        raise FileNotFoundError(f"Missing {lm_path}")

    sys.path.insert(0, str(folder))
    import numpy as np
    import onnxruntime as ort
    from sar_decoder import Decoder

    options = ort.SessionOptions()
    options.intra_op_num_threads = threads
    options.inter_op_num_threads = 1
    session = ort.InferenceSession(
        str(acoustic_path),
        options,
        providers=["CPUExecutionProvider"],
    )
    decoder = Decoder(folder)
    return np, session, decoder


def transcribe_samples(np, session, decoder, samples):
    if len(samples) < MIN_SAMPLES:
        return "", 0
    if len(samples) > MAX_SAMPLES:
        raise ValueError("Audio exceeds 30 minute maximum")
    if not np.isfinite(samples).all():
        raise ValueError("Audio contains non-finite samples")

    parts = []
    completed = 0
    for start, end in audio_chunks(samples):
        values = normalize_chunk(np, samples[start:end])
        if len(values) > 168000:
            raise ValueError("Audio chunk exceeds model bounds")
        if np.any(np.abs(values) > 1e-5):
            logits = session.run(None, {"audio": values[None]})[0][0]
            if logits.ndim != 2 or logits.shape[1] != 9865 or not np.isfinite(logits).all():
                raise ValueError("Model returned invalid acoustic output")
            text = decoder.decode(top_rows(np, logits)).strip()
            if text:
                parts.append(text)
        completed += 1
    return " ".join(parts), completed


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--model-dir", type=Path, required=True)
    parser.add_argument("--threads", type=int, default=2)
    args = parser.parse_args()

    # Reserve stdout exclusively for framed JSON responses so third-party
    # libraries cannot corrupt the protocol stream.
    protocol_out = sys.stdout.buffer
    sys.stdout = sys.stderr

    try:
        np, session, decoder = load_runtime(args.model_dir, args.threads)
    except Exception as error:
        emit(protocol_out, {"event": "error", "error": str(error)})
        return 1

    emit(
        protocol_out,
        {
            "event": "ready",
            "checkpoint": EXPECTED_SAR_CONFIG["checkpoint"],
            "vocab_size": EXPECTED_SAR_CONFIG["vocabSize"],
        },
    )

    stdin_buf = sys.stdin.buffer
    try:
        while True:
            raw_line = stdin_buf.readline()
            if not raw_line:
                break
            line = raw_line.decode("utf-8", errors="replace").strip()
            if not line:
                continue

            req_id = None
            try:
                req = json.loads(line)
                req_id = req.get("id")
                cmd = req.get("cmd")
                if cmd == "ping":
                    emit(protocol_out, {"id": req_id, "ok": True})
                elif cmd == "shutdown":
                    emit(protocol_out, {"id": req_id, "ok": True})
                    break
                elif cmd == "transcribe":
                    sample_count = int(req.get("samples", 0))
                    if sample_count < 0 or sample_count > MAX_SAMPLES:
                        raise ValueError(f"Invalid sample count: {sample_count}")
                    payload = read_exact(stdin_buf, sample_count * 4)
                    samples = np.frombuffer(payload, dtype="<f4")
                    started = time.perf_counter()
                    text, completed = transcribe_samples(np, session, decoder, samples)
                    elapsed_ms = int((time.perf_counter() - started) * 1000)
                    emit(
                        protocol_out,
                        {
                            "id": req_id,
                            "ok": True,
                            "text": text,
                            "chunks": completed,
                            "elapsed_ms": elapsed_ms,
                        },
                    )
                else:
                    emit(
                        protocol_out,
                        {"id": req_id, "ok": False, "error": f"Unknown command: {cmd}"},
                    )
            except EOFError as error:
                emit(protocol_out, {"id": req_id, "ok": False, "error": str(error)})
                break
            except Exception as error:
                emit(protocol_out, {"id": req_id, "ok": False, "error": str(error)})
    finally:
        decoder.close()
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
