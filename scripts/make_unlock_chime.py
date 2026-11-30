#!/usr/bin/env python3
"""Writes ui/desktop/assets/unlock_chime.wav: the unlock sound, synthesized here from sines (no samples).

Two soft bell notes a fifth apart (A5, then E6), 0.64 s, mono 16-bit 22,050 Hz, peak -10 dBFS.
"""
import math
import struct
import wave
from pathlib import Path

RATE = 22_050
SECONDS = 0.64
NOTES = [(0.0, 880.00, 0.8), (0.11, 1318.51, 1.0)]  # start (s), pitch (Hz), level
PARTIALS = [(1.0, 1.0, 7.0), (2.0, 0.28, 11.0), (3.01, 0.10, 18.0)]  # ratio, level, decay (1/s)
PEAK = 10 ** (-10 / 20)
OUT = Path(__file__).resolve().parent.parent / "ui/desktop/assets/unlock_chime.wav"


def sample(t: float) -> float:
    total = 0.0
    for start, pitch, level in NOTES:
        dt = t - start
        if dt < 0:
            continue
        attack = min(1.0, dt / 0.006)
        for ratio, amount, decay in PARTIALS:
            total += level * amount * attack * math.exp(-decay * dt) * math.sin(2 * math.pi * pitch * ratio * dt)
    # A short fade to silence, so the end never clicks.
    return total * min(1.0, max(0.0, (SECONDS - t) / 0.12))


values = [sample(i / RATE) for i in range(int(RATE * SECONDS))]
scale = PEAK / max(abs(v) for v in values) * 32767
with wave.open(str(OUT), "wb") as out:
    out.setnchannels(1)
    out.setsampwidth(2)
    out.setframerate(RATE)
    out.writeframes(b"".join(struct.pack("<h", round(v * scale)) for v in values))
