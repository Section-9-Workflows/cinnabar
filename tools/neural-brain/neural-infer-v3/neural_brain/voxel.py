"""Decode the archived voxel field into the model's 3D input planes.

The wire format is defined by ``VOXEL-CONTRACT.md``: ``classes`` is base64
``uint8`` in (y * Z + z) * X + x order, ``guard`` and ``solid`` are base64
bitsets in the same order. This module is shared by the trainer, the ONNX
export check and the live inference service, so all three decode identically.

Training keeps the compact wire bytes per step and expands them to planes
only inside a collated batch; a whole dataset of expanded planes would be
far larger than the archive itself. Only real recorded voxel fields are
accepted; a missing or malformed field yields the empty grid plus a
validity flag, never invented data.
"""
from __future__ import annotations

import base64
import binascii
import json
import math

import numpy as np

from .schema import (
    VOXEL_BIT_ORDER, VOXEL_BITS_BYTES, VOXEL_CHANNELS, VOXEL_CLASSES_BYTES,
    VOXEL_CLASS_COUNT, VOXEL_DIMS, VOXEL_INPUT_BYTES,
)

X, Y, Z = VOXEL_DIMS
PLANES_SHAPE = (VOXEL_CHANNELS, Y, X, Z)


def _num(value):
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        return None
    return float(value) if math.isfinite(value) else None


def _decode_b64(value, size: int) -> bytes | None:
    """Return exactly ``size`` bytes, or None if the field is unusable."""
    if not isinstance(value, str) or not value or len(value) > VOXEL_INPUT_BYTES:
        return None
    try:
        raw = base64.b64decode(value, validate=True)
    except (binascii.Error, ValueError):
        return None
    return raw if len(raw) == size else None


def compact_from_voxel(voxel, threats=None, nearby_players=None) -> dict | None:
    """Return the small wire representation of a valid voxel field, or None."""
    if not isinstance(voxel, dict) or voxel.get("v") != 1 or voxel.get("dims") != [X, Y, Z]:
        return None
    classes = _decode_b64(voxel.get("classes"), VOXEL_CLASSES_BYTES)
    guard = _decode_b64(voxel.get("guard"), VOXEL_BITS_BYTES)
    solid = _decode_b64(voxel.get("solid"), VOXEL_BITS_BYTES)
    if classes is None or guard is None or solid is None:
        return None
    return {
        "classes": classes, "guard": guard, "solid": solid,
        "origin": voxel.get("origin"), "threats": threats, "players": nearby_players,
        "unloaded": voxel.get("unloaded"),
    }


def planes_from_compact(compact) -> np.ndarray:
    """Expand one compact wire record into float32 planes of shape PLANES_SHAPE."""
    planes = np.zeros(PLANES_SHAPE, dtype=np.float32)
    if not isinstance(compact, dict):
        return planes
    ids = np.frombuffer(compact["classes"], dtype=np.uint8).reshape(Y, Z, X).transpose(0, 2, 1)
    ids = np.minimum(ids.astype(np.int32), VOXEL_CLASS_COUNT - 1)
    for channel in range(VOXEL_CLASS_COUNT):
        planes[channel] = (ids == channel)
    def _bits(raw: bytes) -> np.ndarray:
        bits = np.unpackbits(np.frombuffer(raw, dtype=np.uint8),
                             bitorder=VOXEL_BIT_ORDER)[:VOXEL_CLASSES_BYTES]
        return bits.reshape(Y, Z, X).transpose(0, 2, 1).astype(np.float32)
    planes[VOXEL_CLASS_COUNT] = _bits(compact["guard"])
    planes[VOXEL_CLASS_COUNT + 1] = _bits(compact["solid"])
    origin = compact.get("origin")
    if isinstance(origin, (list, tuple)) and len(origin) >= 3:
        ox, oy, oz = (_num(v) for v in origin[:3])
        if None not in (ox, oy, oz):
            for channel, key in ((VOXEL_CLASS_COUNT + 2, "threats"),
                                 (VOXEL_CLASS_COUNT + 3, "players")):
                items = compact.get(key)
                for item in items if isinstance(items, (list, tuple)) else []:
                    if not isinstance(item, dict):
                        continue
                    pos = item.get("position") or item.get("pos")
                    if not isinstance(pos, (list, tuple)) or len(pos) < 3:
                        continue
                    px, py, pz = (_num(v) for v in pos[:3])
                    if None in (px, py, pz):
                        continue
                    ix, iy, iz = (int(math.floor(px - ox)), int(math.floor(py - oy)),
                                  int(math.floor(pz - oz)))
                    if 0 <= ix < X and 0 <= iy < Y and 0 <= iz < Z:
                        planes[channel, iy, ix, iz] = 1.0
    return planes


def decode_voxel(voxel, threats=None, nearby_players=None) -> tuple[np.ndarray, bool]:
    """Return (planes, valid) for one live observation's voxel field."""
    compact = compact_from_voxel(voxel, threats, nearby_players)
    return (planes_from_compact(compact) if compact is not None
            else np.zeros(PLANES_SHAPE, dtype=np.float32)), compact is not None


def compact_from_row(row: dict) -> dict | None:
    """Decode a training row's ``voxel_json`` column into compact wire bytes."""
    raw = row.get("voxel_json")
    if isinstance(raw, str) and raw:
        try:
            voxel = json.loads(raw)
        except ValueError:
            return None
    else:
        voxel = row.get("voxel")
    threats = row.get("threats_json")
    if isinstance(threats, str):
        try:
            threats = json.loads(threats or "[]")
        except ValueError:
            threats = []
    players = row.get("nearby_players_json")
    if isinstance(players, str):
        try:
            players = json.loads(players or "[]")
        except ValueError:
            players = []
    return compact_from_voxel(voxel, threats, players)


def voxel_from_row(row: dict) -> tuple[np.ndarray, bool]:
    """Decode a training row into planes and validity (live-sized, per step)."""
    compact = compact_from_row(row)
    return (planes_from_compact(compact) if compact is not None
            else np.zeros(PLANES_SHAPE, dtype=np.float32)), compact is not None
