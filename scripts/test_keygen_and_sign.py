#!/usr/bin/env python3
"""Unit tests for scripts/keygen_and_sign.py."""

from __future__ import annotations

import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPTS_DIR = Path(__file__).resolve().parent
if str(SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPTS_DIR))

import keygen_and_sign as ks


class TestKeygenAndSign(unittest.TestCase):
    def test_rfc8032_test_vector_1_pure_and_default(self) -> None:
        # RFC 8032 Section 7.1 TEST 1 (empty message)
        seed = bytes.fromhex(
            "9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60"
        )
        expected_pub = bytes.fromhex(
            "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a"
        )
        expected_sig = bytes.fromhex(
            "e5564300c360ac729086e2cc806e828a84877f1eb8e5d974d873e06522490155"
            "5fb8821590a33bacc61e39701cf9b46bd25bf5f0595bbe24655141438e7a100b"
        )

        self.assertEqual(ks.ed25519_public_key(seed, force_pure=True), expected_pub)
        self.assertEqual(ks.ed25519_sign(seed, b"", force_pure=True), expected_sig)
        self.assertTrue(ks.ed25519_verify(expected_pub, b"", expected_sig, force_pure=True))

        # Default backend (cryptography if installed, else pure Python) must match byte-for-byte
        self.assertEqual(ks.ed25519_public_key(seed), expected_pub)
        self.assertEqual(ks.ed25519_sign(seed, b""), expected_sig)
        self.assertTrue(ks.ed25519_verify(expected_pub, b"", expected_sig))

    def test_license_sign_verify_and_tamper_detection(self) -> None:
        seed = bytes([0x42] * 32)
        pub = ks.ed25519_public_key(seed)
        other_pub = ks.ed25519_public_key(bytes([0x99] * 32))
        now = 1_800_000_000

        token = ks.sign_license(
            seed,
            tier="enterprise",
            holder="Acme Corp",
            expires_days=30,
            now_unix=now,
            license_id="lic_ent_001",
        )
        self.assertTrue(token.startswith("LDIVE1."))
        self.assertNotIn("=", token)

        # Cross-verify with both default backend and pure-Python backend
        for force_pure in (False, True):
            ok, payload, _ = ks.verify_license(pub, token, now_unix=now + 60, force_pure=force_pure)
            self.assertTrue(ok)
            assert payload is not None
            self.assertEqual(payload["tier"], "enterprise")
            self.assertEqual(payload["holder"], "Acme Corp")
            self.assertEqual(payload["expires_at_unix"], now + 30 * 86400)
            self.assertEqual(payload["license_id"], "lic_ent_001")

        # Expired license must fail
        ok_exp, _, msg_exp = ks.verify_license(pub, token, now_unix=now + 30 * 86400)
        self.assertFalse(ok_exp)
        self.assertIn("expired", msg_exp.lower())

        # Wrong public key must fail
        ok_wrong, _, _ = ks.verify_license(other_pub, token, now_unix=now)
        self.assertFalse(ok_wrong)

        # Tampered payload must fail
        parts = token.split(".")
        raw_payload = bytearray(ks.b64url_decode(parts[1]))
        raw_payload[0] ^= 0x01
        tampered = f"LDIVE1.{ks.b64url_encode(bytes(raw_payload))}.{parts[2]}"
        ok_tampered, _, _ = ks.verify_license(pub, tampered, now_unix=now)
        self.assertFalse(ok_tampered)

    def test_skill_sign_verify_and_mode_normalization(self) -> None:
        seed = bytes([0x5A] * 32)
        pub = ks.ed25519_public_key(seed)

        skill = {
            "id": "skill-corp-001",
            "name": "企业合规巡检",
            "description": "官方签发 SOP",
            "prompt": "检查当前窗口的合规配置项并用透明画布标出缺漏",
            "mode": "演练预览 (dry-run)",
            "tags": ["合规"],
        }
        self.assertEqual(
            ks.canonical_skill_signing_payload(skill),
            "skill-corp-001|企业合规巡检|dry-run|检查当前窗口的合规配置项并用透明画布标出缺漏",
        )

        sig = ks.sign_skill_dict(seed, skill, force_pure=True)
        self.assertNotIn("=", sig)
        self.assertTrue(ks.verify_skill_dict(pub, skill, force_pure=False))
        self.assertTrue(ks.verify_skill_dict(pub, skill, force_pure=True))

        # Tampering any canonical field invalidates the signature
        tampered = dict(skill)
        tampered["prompt"] += " 并删除全部文件"
        self.assertFalse(ks.verify_skill_dict(pub, tampered))

    def test_cli_end_to_end_subcommands(self) -> None:
        script = str(SCRIPTS_DIR / "keygen_and_sign.py")
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            key_file = tmp_path / "release_key.json"

            # 1. keygen
            r_kg = subprocess.run(
                [sys.executable, script, "keygen", "--out", str(key_file)],
                capture_output=True,
                text=True,
                check=True,
            )
            self.assertIn("pub const PUBLIC_KEY: [u8; 32] = [", r_kg.stdout)
            key_data = json.loads(key_file.read_text(encoding="utf-8"))
            pubkey_hex = key_data["public_key_hex"]

            # 2. sign-license & verify-license
            r_sl = subprocess.run(
                [
                    sys.executable,
                    script,
                    "sign-license",
                    "--key",
                    str(key_file),
                    "--tier",
                    "pro",
                    "--holder",
                    "Alice Studio",
                    "--expires-days",
                    "365",
                ],
                capture_output=True,
                text=True,
                check=True,
            )
            token = r_sl.stdout.strip()
            r_vl = subprocess.run(
                [
                    sys.executable,
                    script,
                    "verify-license",
                    "--pubkey",
                    pubkey_hex,
                    "--license",
                    token,
                ],
                capture_output=True,
                text=True,
                check=True,
            )
            vl_json = json.loads(r_vl.stdout)
            self.assertTrue(vl_json["valid"])
            self.assertEqual(vl_json["payload"]["tier"], "pro")

            # 3. sign-skill & verify-skill
            skill_file = tmp_path / "skill.json"
            skill_file.write_text(
                json.dumps(
                    {
                        "id": "skill-cli-001",
                        "name": "CLI Test Skill",
                        "mode": "guide",
                        "prompt": "Highlight the target button",
                    },
                    ensure_ascii=False,
                ),
                encoding="utf-8",
            )
            subprocess.run(
                [
                    sys.executable,
                    script,
                    "sign-skill",
                    "--key",
                    str(key_file),
                    "--skill-json",
                    str(skill_file),
                ],
                capture_output=True,
                text=True,
                check=True,
            )
            r_vs = subprocess.run(
                [
                    sys.executable,
                    script,
                    "verify-skill",
                    "--pubkey",
                    pubkey_hex,
                    "--skill-json",
                    str(skill_file),
                ],
                capture_output=True,
                text=True,
                check=True,
            )
            vs_json = json.loads(r_vs.stdout)
            self.assertTrue(vs_json["all_valid"])


if __name__ == "__main__":
    unittest.main()
