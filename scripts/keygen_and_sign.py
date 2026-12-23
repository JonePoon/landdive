#!/usr/bin/env python3
"""Landdive Ed25519 keygen, offline license signer/verifier, and Visual Skill signer/verifier.

Wire formats strictly match:
- src/license.rs: `LDIVE1.<payload_b64url>.<sig_b64url>` (no-padding base64url)
- src/skills.rs:  `id|name|mode|prompt` UTF-8 payload, no-padding base64url signature

Uses `cryptography` when available, with a built-in pure-Python RFC 8032 Ed25519
fallback so the script runs with zero external dependencies.
"""

from __future__ import annotations

import argparse
import base64
import hashlib
import json
import os
import secrets
import sys
import time
from pathlib import Path
from typing import Any

try:
    from cryptography.hazmat.primitives import serialization
    from cryptography.hazmat.primitives.asymmetric import ed25519 as _crypto_ed25519

    HAS_CRYPTOGRAPHY = True
except Exception:
    _crypto_ed25519 = None
    serialization = None
    HAS_CRYPTOGRAPHY = False

LICENSE_PREFIX = "LDIVE1"
VALID_TIERS = ("free", "pro", "team", "enterprise")


# ---------------------------------------------------------------------------
# Pure-Python RFC 8032 Ed25519 (zero external dependencies)
# ---------------------------------------------------------------------------
class _PureEd25519:
    """Minimal RFC 8032 Ed25519 implementation using standard Python integers."""

    P = 2**255 - 19
    L = 2**252 + 27742317777372353535851937790883648493
    D = (-121665 * pow(121666, P - 2, P)) % P
    I = pow(2, (P - 1) // 4, P)

    @classmethod
    def _xrecover(cls, y: int) -> int:
        p = cls.P
        xx = (y * y - 1) * pow(cls.D * y * y + 1, p - 2, p) % p
        x = pow(xx, (p + 3) // 8, p)
        if (x * x - xx) % p != 0:
            x = (x * cls.I) % p
        if x % 2 != 0:
            x = p - x
        return x

    @classmethod
    def _point_add(cls, p1: tuple[int, int, int, int], p2: tuple[int, int, int, int]) -> tuple[int, int, int, int]:
        p = cls.P
        x1, y1, z1, t1 = p1
        x2, y2, z2, t2 = p2
        a = ((y1 - x1) * (y2 - x2)) % p
        b = ((y1 + x1) * (y2 + x2)) % p
        c = (2 * cls.D * t1 * t2) % p
        d = (2 * z1 * z2) % p
        e = (b - a) % p
        f = (d - c) % p
        g = (d + c) % p
        h = (b + a) % p
        return ((e * f) % p, (g * h) % p, (f * g) % p, (e * h) % p)

    @classmethod
    def _scalar_mult(cls, scalar: int, point: tuple[int, int, int, int]) -> tuple[int, int, int, int]:
        acc = (0, 1, 1, 0)
        addend = point
        while scalar > 0:
            if scalar & 1:
                acc = cls._point_add(acc, addend)
            addend = cls._point_add(addend, addend)
            scalar >>= 1
        return acc

    @classmethod
    def _base_point(cls) -> tuple[int, int, int, int]:
        by = (4 * pow(5, cls.P - 2, cls.P)) % cls.P
        bx = cls._xrecover(by)
        return (bx, by, 1, (bx * by) % cls.P)

    @classmethod
    def _encode_point(cls, pt: tuple[int, int, int, int]) -> bytes:
        p = cls.P
        x, y, z, _ = pt
        zi = pow(z, p - 2, p)
        x = (x * zi) % p
        y = (y * zi) % p
        return (y | ((x & 1) << 255)).to_bytes(32, "little")

    @classmethod
    def _decode_point(cls, data: bytes) -> tuple[int, int, int, int] | None:
        if len(data) != 32:
            return None
        p = cls.P
        y = int.from_bytes(data, "little")
        sign = (y >> 255) & 1
        y &= (1 << 255) - 1
        if y >= p:
            return None
        xx = (y * y - 1) * pow(cls.D * y * y + 1, p - 2, p) % p
        if xx == 0:
            if sign:
                return None
            x = 0
        else:
            x = pow(xx, (p + 3) // 8, p)
            if (x * x - xx) % p != 0:
                x = (x * cls.I) % p
            if (x * x - xx) % p != 0:
                return None
            if (x & 1) != sign:
                x = p - x
        return (x, y, 1, (x * y) % p)

    @classmethod
    def _clamp_scalar(cls, seed: bytes) -> tuple[int, bytes]:
        digest = hashlib.sha512(seed).digest()
        a_bytes = bytearray(digest[:32])
        a_bytes[0] &= 248
        a_bytes[31] &= 127
        a_bytes[31] |= 64
        return int.from_bytes(a_bytes, "little"), digest[32:]

    @classmethod
    def public_key(cls, seed: bytes) -> bytes:
        if len(seed) != 32:
            raise ValueError("Ed25519 private seed must be 32 bytes")
        a, _ = cls._clamp_scalar(seed)
        return cls._encode_point(cls._scalar_mult(a, cls._base_point()))

    @classmethod
    def sign(cls, seed: bytes, message: bytes) -> bytes:
        if len(seed) != 32:
            raise ValueError("Ed25519 private seed must be 32 bytes")
        a, prefix = cls._clamp_scalar(seed)
        pub = cls._encode_point(cls._scalar_mult(a, cls._base_point()))
        r = int.from_bytes(hashlib.sha512(prefix + message).digest(), "little") % cls.L
        r_enc = cls._encode_point(cls._scalar_mult(r, cls._base_point()))
        k = int.from_bytes(hashlib.sha512(r_enc + pub + message).digest(), "little") % cls.L
        s = (r + k * a) % cls.L
        return r_enc + s.to_bytes(32, "little")

    @classmethod
    def verify(cls, pubkey: bytes, message: bytes, signature: bytes) -> bool:
        if len(pubkey) != 32 or len(signature) != 64:
            return False
        a_pt = cls._decode_point(pubkey)
        r_pt = cls._decode_point(signature[:32])
        if a_pt is None or r_pt is None:
            return False
        s = int.from_bytes(signature[32:], "little")
        if s >= cls.L:
            return False
        k = int.from_bytes(hashlib.sha512(signature[:32] + pubkey + message).digest(), "little") % cls.L
        lhs = cls._scalar_mult(s, cls._base_point())
        rhs = cls._point_add(r_pt, cls._scalar_mult(k, a_pt))
        return cls._encode_point(lhs) == cls._encode_point(rhs)


# ---------------------------------------------------------------------------
# Unified Ed25519 primitives (cryptography preferred, pure-Python fallback)
# ---------------------------------------------------------------------------
def ed25519_public_key(seed: bytes, *, force_pure: bool = False) -> bytes:
    if len(seed) != 32:
        raise ValueError("Ed25519 private seed must be exactly 32 bytes")
    if HAS_CRYPTOGRAPHY and not force_pure:
        priv = _crypto_ed25519.Ed25519PrivateKey.from_private_bytes(seed)
        return priv.public_key().public_bytes(
            encoding=serialization.Encoding.Raw,
            format=serialization.PublicFormat.Raw,
        )
    return _PureEd25519.public_key(seed)


def ed25519_sign(seed: bytes, message: bytes, *, force_pure: bool = False) -> bytes:
    if len(seed) != 32:
        raise ValueError("Ed25519 private seed must be exactly 32 bytes")
    if HAS_CRYPTOGRAPHY and not force_pure:
        priv = _crypto_ed25519.Ed25519PrivateKey.from_private_bytes(seed)
        return priv.sign(message)
    return _PureEd25519.sign(seed, message)


def ed25519_verify(pubkey: bytes, message: bytes, signature: bytes, *, force_pure: bool = False) -> bool:
    if len(pubkey) != 32 or len(signature) != 64:
        return False
    if HAS_CRYPTOGRAPHY and not force_pure:
        try:
            pub = _crypto_ed25519.Ed25519PublicKey.from_public_bytes(pubkey)
            pub.verify(signature, message)
            return True
        except Exception:
            return False
    return _PureEd25519.verify(pubkey, message, signature)


# ---------------------------------------------------------------------------
# Base64URL helpers & key I/O
# ---------------------------------------------------------------------------
def b64url_encode(data: bytes) -> str:
    return base64.urlsafe_b64encode(data).rstrip(b"=").decode("ascii")


def b64url_decode(text: str) -> bytes:
    clean = text.strip().rstrip("=")
    pad = "=" * ((4 - len(clean) % 4) % 4)
    return base64.urlsafe_b64decode((clean + pad).encode("ascii"))


def format_rust_public_key_const(pubkey: bytes, const_name: str = "PUBLIC_KEY") -> str:
    hex_items = [f"0x{b:02x}" for b in pubkey]
    lines = [", ".join(hex_items[i : i + 12]) for i in range(0, len(hex_items), 12)]
    body = ",\n    ".join(lines)
    return f"pub const {const_name}: [u8; 32] = [\n    {body},\n];"


def load_private_seed(key_path: str | Path) -> bytes:
    raw = Path(key_path).read_text(encoding="utf-8").strip()
    if raw.startswith("{"):
        obj = json.loads(raw)
        hex_seed = obj.get("private_key_hex") or obj.get("seed_hex")
        if not hex_seed:
            raise ValueError(f"Key file {key_path} JSON missing 'private_key_hex'")
        seed = bytes.fromhex(hex_seed.strip())
    else:
        seed = bytes.fromhex(raw)
    if len(seed) != 32:
        raise ValueError(f"Expected 32-byte Ed25519 seed, got {len(seed)} bytes")
    return seed


def parse_pubkey_hex(pubkey_hex: str) -> bytes:
    clean = pubkey_hex.strip().removeprefix("0x").removeprefix("0X")
    data = bytes.fromhex(clean)
    if len(data) != 32:
        raise ValueError(f"Expected 32-byte Ed25519 public key (64 hex chars), got {len(data)} bytes")
    return data


# ---------------------------------------------------------------------------
# License signing & verification (aligned with src/license.rs)
# ---------------------------------------------------------------------------
def sign_license(
    seed: bytes,
    tier: str,
    holder: str | None = None,
    expires_days: int | None = None,
    *,
    now_unix: int | None = None,
    license_id: str | None = None,
    force_pure: bool = False,
) -> str:
    tier_norm = tier.strip().lower()
    if tier_norm not in VALID_TIERS:
        raise ValueError(f"Invalid tier {tier!r}; expected one of {VALID_TIERS}")

    issued_at = int(time.time()) if now_unix is None else int(now_unix)
    payload: dict[str, Any] = {"tier": tier_norm}
    if holder is not None and holder.strip():
        payload["holder"] = holder.strip()
    if expires_days is not None:
        if expires_days <= 0:
            raise ValueError("--expires-days must be a positive integer")
        payload["expires_at_unix"] = issued_at + int(expires_days) * 86400
    payload["issued_at_unix"] = issued_at
    if license_id is not None and license_id.strip():
        payload["license_id"] = license_id.strip()

    json_bytes = json.dumps(payload, separators=(",", ":"), ensure_ascii=False).encode("utf-8")
    payload_b64 = b64url_encode(json_bytes)
    signing_input = f"{LICENSE_PREFIX}.{payload_b64}".encode("ascii")
    sig = ed25519_sign(seed, signing_input, force_pure=force_pure)
    sig_b64 = b64url_encode(sig)
    return f"{LICENSE_PREFIX}.{payload_b64}.{sig_b64}"


def verify_license(
    pubkey: bytes,
    token: str,
    *,
    now_unix: int | None = None,
    force_pure: bool = False,
) -> tuple[bool, dict[str, Any] | None, str]:
    trimmed = token.strip()
    parts = trimmed.split(".")
    if len(parts) != 3 or parts[0] != LICENSE_PREFIX:
        return False, None, "Invalid format: expected LDIVE1.<payload>.<signature>"

    payload_clean = parts[1].rstrip("=")
    sig_clean = parts[2].rstrip("=")
    if not payload_clean or not sig_clean:
        return False, None, "Empty payload or signature segment"

    try:
        sig_bytes = b64url_decode(sig_clean)
    except Exception:
        return False, None, "Signature Base64URL decode failed"
    if len(sig_bytes) != 64:
        return False, None, "Invalid signature length (expected 64 bytes)"

    signed_message = f"{LICENSE_PREFIX}.{payload_clean}".encode("ascii")
    if not ed25519_verify(pubkey, signed_message, sig_bytes, force_pure=force_pure):
        return False, None, "Ed25519 signature verification failed"

    try:
        payload = json.loads(b64url_decode(payload_clean).decode("utf-8"))
    except Exception:
        return False, None, "Payload Base64URL/JSON decode failed"

    if not isinstance(payload, dict) or payload.get("tier") not in VALID_TIERS:
        return False, None, "Invalid license payload tier"

    now = int(time.time()) if now_unix is None else int(now_unix)
    exp = payload.get("expires_at_unix")
    if exp is not None and now >= int(exp):
        return False, payload, f"License expired at unix timestamp {exp}"

    return True, payload, "License signature valid"


# ---------------------------------------------------------------------------
# Skill signing & verification (aligned with src/skills.rs)
# ---------------------------------------------------------------------------
def normalize_skill_mode(raw: str) -> str:
    key = (raw or "").strip().lower()
    if key in ("drive", "auto", "自动操控", "自动操控 (drive)"):
        return "drive"
    if key in ("guide", "annotate", "仅标注指导", "仅标注指导 (guide)"):
        return "guide"
    if key in ("dry-run", "dry_run", "dryrun", "演练预览", "演练预览 (dry-run)"):
        return "dry-run"
    if key == "":
        return "guide"
    return key


def canonical_skill_signing_payload(skill: dict[str, Any]) -> str:
    skill_id = str(skill.get("id", "")).strip()
    name = str(skill.get("name", "")).strip()
    mode = normalize_skill_mode(str(skill.get("mode", "")))
    prompt = str(skill.get("prompt", "")).strip()
    return f"{skill_id}|{name}|{mode}|{prompt}"


def sign_skill_dict(seed: bytes, skill: dict[str, Any], *, force_pure: bool = False) -> str:
    payload = canonical_skill_signing_payload(skill).encode("utf-8")
    sig = ed25519_sign(seed, payload, force_pure=force_pure)
    sig_b64 = b64url_encode(sig)
    skill["signature"] = sig_b64
    return sig_b64


def verify_skill_dict(pubkey: bytes, skill: dict[str, Any], *, force_pure: bool = False) -> bool:
    raw_sig = skill.get("signature")
    if not isinstance(raw_sig, str) or not raw_sig.strip():
        return False
    clean_sig = raw_sig.strip().rstrip("=")
    if not clean_sig:
        return False
    sig_bytes: bytes | None = None
    for decoder in (b64url_decode, lambda s: base64.b64decode(s + "=" * ((4 - len(s) % 4) % 4))):
        try:
            sig_bytes = decoder(clean_sig)
            break
        except Exception:
            continue
    if sig_bytes is None or len(sig_bytes) != 64:
        return False
    payload = canonical_skill_signing_payload(skill).encode("utf-8")
    return ed25519_verify(pubkey, payload, sig_bytes, force_pure=force_pure)


# ---------------------------------------------------------------------------
# CLI subcommands
# ---------------------------------------------------------------------------
def cmd_keygen(args: argparse.Namespace) -> int:
    seed = secrets.token_bytes(32)
    pub = ed25519_public_key(seed)
    key_record = {
        "algorithm": "Ed25519",
        "private_key_hex": seed.hex(),
        "public_key_hex": pub.hex(),
    }
    if args.out:
        out_path = Path(args.out)
        out_path.parent.mkdir(parents=True, exist_ok=True)
        out_path.write_text(json.dumps(key_record, indent=2) + "\n", encoding="utf-8")
        try:
            os.chmod(out_path, 0o600)
        except OSError:
            pass
        print(f"Saved private key to: {out_path}")
    else:
        print(f"PRIVATE_KEY_HEX={seed.hex()}")
    print(f"PUBLIC_KEY_HEX={pub.hex()}")
    print(format_rust_public_key_const(pub, const_name="PUBLIC_KEY"))
    return 0


def cmd_sign_license(args: argparse.Namespace) -> int:
    seed = load_private_seed(args.key)
    token = sign_license(
        seed=seed,
        tier=args.tier,
        holder=args.holder,
        expires_days=args.expires_days,
        license_id=args.license_id,
    )
    print(token)
    return 0


def cmd_verify_license(args: argparse.Namespace) -> int:
    pubkey = parse_pubkey_hex(args.pubkey)
    ok, payload, message = verify_license(pubkey, args.license, now_unix=args.now)
    result = {"valid": ok, "message": message, "payload": payload}
    print(json.dumps(result, ensure_ascii=False, indent=2))
    return 0 if ok else 1


def cmd_sign_skill(args: argparse.Namespace) -> int:
    seed = load_private_seed(args.key)
    path = Path(args.skill_json)
    data = json.loads(path.read_text(encoding="utf-8"))
    if isinstance(data, list):
        for item in data:
            sign_skill_dict(seed, item)
    elif isinstance(data, dict):
        sign_skill_dict(seed, data)
    else:
        raise ValueError("skill JSON must be an object or array of objects")

    out_path = Path(args.out) if args.out else path
    out_path.write_text(json.dumps(data, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    print(f"Signed skill JSON written to: {out_path}")
    return 0


def cmd_verify_skill(args: argparse.Namespace) -> int:
    pubkey = parse_pubkey_hex(args.pubkey)
    path = Path(args.skill_json)
    data = json.loads(path.read_text(encoding="utf-8"))
    items = data if isinstance(data, list) else [data]
    all_ok = True
    results = []
    for item in items:
        ok = verify_skill_dict(pubkey, item)
        all_ok = all_ok and ok
        results.append({"id": item.get("id"), "valid": ok})
    print(json.dumps({"all_valid": all_ok, "results": results}, ensure_ascii=False, indent=2))
    return 0 if all_ok else 1


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description="Landdive Ed25519 keygen, offline license signer/verifier, and Visual Skill signer/verifier."
    )
    sub = parser.add_subparsers(dest="command", required=True)

    p_kg = sub.add_parser("keygen", help="Generate Ed25519 keypair and print Rust PUBLIC_KEY const")
    p_kg.add_argument("--out", help="Optional path to save keypair JSON (private_key_hex + public_key_hex)")
    p_kg.set_defaults(func=cmd_keygen)

    p_sl = sub.add_parser("sign-license", help="Sign an offline LDIVE1 license token")
    p_sl.add_argument("--key", required=True, help="Path to Ed25519 private key file (hex or keygen JSON)")
    p_sl.add_argument("--tier", required=True, choices=["pro", "team", "enterprise"], help="License tier")
    p_sl.add_argument("--holder", required=True, help="License holder name")
    p_sl.add_argument("--expires-days", type=int, default=None, help="Optional validity duration in days")
    p_sl.add_argument("--license-id", default=None, help="Optional license_id string")
    p_sl.set_defaults(func=cmd_sign_license)

    p_vl = sub.add_parser("verify-license", help="Verify an offline LDIVE1 license token")
    p_vl.add_argument("--pubkey", required=True, help="32-byte Ed25519 public key in hex")
    p_vl.add_argument("--license", required=True, help="LDIVE1.<payload>.<sig> token string")
    p_vl.add_argument("--now", type=int, default=None, help="Optional unix timestamp override for expiry check")
    p_vl.set_defaults(func=cmd_verify_license)

    p_ss = sub.add_parser("sign-skill", help="Sign a Visual Skill JSON file (object or array)")
    p_ss.add_argument("--key", required=True, help="Path to Ed25519 private key file (hex or keygen JSON)")
    p_ss.add_argument("--skill-json", required=True, help="Path to skill JSON file")
    p_ss.add_argument("--out", default=None, help="Optional output path (defaults to in-place update)")
    p_ss.set_defaults(func=cmd_sign_skill)

    p_vs = sub.add_parser("verify-skill", help="Verify a Visual Skill JSON file (object or array)")
    p_vs.add_argument("--pubkey", required=True, help="32-byte Ed25519 public key in hex")
    p_vs.add_argument("--skill-json", required=True, help="Path to skill JSON file")
    p_vs.set_defaults(func=cmd_verify_skill)

    return parser


def main(argv: list[str] | None = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)
    return args.func(args)


if __name__ == "__main__":
    sys.exit(main())
