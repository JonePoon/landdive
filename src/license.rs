//! Offline Ed25519 Open-Core license verification and entitlement mapping.
//!
//! License token wire format:
//! `LDIVE1.<payload_b64url>.<sig_b64url>`
//!
//! Where `<payload_b64url>` is URL-safe Base64 (no padding) of UTF-8 JSON (`LicensePayload`),
//! and `<sig_b64url>` is URL-safe Base64 (no padding) of the 64-byte Ed25519 signature over
//! the ASCII domain-separated message `LDIVE1.<payload_b64url>`.

use std::time::{SystemTime, UNIX_EPOCH};

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use ring::signature::{ED25519, UnparsedPublicKey};
use serde::{Deserialize, Serialize};

/// Wire prefix for version-1 Landdive offline license tokens.
pub const LICENSE_PREFIX: &str = "LDIVE1";

/// Embedded Ed25519 public key used to verify official offline Landdive licenses.
/// Replace with the production release signing public key when cutting commercial builds;
/// the corresponding private key is never stored in this repository.
pub const DEFAULT_PUBLIC_KEY: [u8; 32] = [
    0x3b, 0x6a, 0x27, 0xbc, 0xce, 0xb6, 0xa4, 0x2d, 0x62, 0xa3, 0xa8, 0xd0, 0x2a, 0x6f, 0x0d,
    0x73, 0x65, 0x32, 0x15, 0x77, 0x1d, 0xe2, 0x43, 0xa6, 0x3a, 0xc0, 0x48, 0xa1, 0x8b, 0x59,
    0xda, 0x29,
];

/// Commercial / community license tier.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LicenseTier {
    Free,
    Pro,
    Team,
    Enterprise,
}

impl LicenseTier {
    /// Human-readable short tier label for UI badges.
    pub fn label(self) -> &'static str {
        match self {
            Self::Free => "Free",
            Self::Pro => "Pro",
            Self::Team => "Team",
            Self::Enterprise => "Enterprise",
        }
    }

    /// Map a license tier to its feature entitlements.
    pub fn entitlements(self) -> Entitlements {
        match self {
            Self::Free => Entitlements {
                cloud_routing: false,
                visual_skills: false,
                unlimited_history: false,
                enterprise_policy: false,
            },
            Self::Pro => Entitlements {
                cloud_routing: true,
                visual_skills: true,
                unlimited_history: true,
                enterprise_policy: false,
            },
            Self::Team => Entitlements {
                cloud_routing: true,
                visual_skills: true,
                unlimited_history: true,
                enterprise_policy: false,
            },
            Self::Enterprise => Entitlements {
                cloud_routing: true,
                visual_skills: true,
                unlimited_history: true,
                enterprise_policy: true,
            },
        }
    }
}

/// Feature flags unlocked by a verified license tier.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entitlements {
    pub cloud_routing: bool,
    pub visual_skills: bool,
    pub unlimited_history: bool,
    pub enterprise_policy: bool,
}

/// Evaluated offline license status suitable for UI display and feature gating.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LicenseStatus {
    pub tier: LicenseTier,
    pub valid: bool,
    pub holder: Option<String>,
    pub expires_at_unix: Option<u64>,
    pub message: String,
    pub entitlements: Entitlements,
}

/// Signed JSON payload embedded inside an `LDIVE1.<payload>.<sig>` license key.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LicensePayload {
    pub tier: LicenseTier,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub holder: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at_unix: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issued_at_unix: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub license_id: Option<String>,
}

fn free_status(valid: bool, message: impl Into<String>) -> LicenseStatus {
    LicenseStatus {
        tier: LicenseTier::Free,
        valid,
        holder: None,
        expires_at_unix: None,
        message: message.into(),
        entitlements: LicenseTier::Free.entitlements(),
    }
}

fn current_unix_timestamp() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Evaluate an optional offline license key using the embedded official Ed25519 public key
/// and the current system wall-clock timestamp.
///
/// - Empty / `None` keys evaluate to `LicenseTier::Free` with `valid = true`.
/// - Valid `LDIVE1.<payload_b64url>.<sig_b64url>` keys unlock the signed tier and entitlements.
/// - Malformed, tampered, or expired keys safely downgrade to `LicenseTier::Free` with `valid = false`.
pub fn evaluate_license(raw: Option<&str>) -> LicenseStatus {
    evaluate_license_with_key_at(raw, &DEFAULT_PUBLIC_KEY, current_unix_timestamp())
}

/// Evaluate an optional offline license key against an explicit Ed25519 public key and Unix time.
pub fn evaluate_license_with_key_at(
    raw: Option<&str>,
    public_key: &[u8; 32],
    now_unix: u64,
) -> LicenseStatus {
    let Some(trimmed) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return free_status(true, "Free 免费版（自带 API Key 无限制使用核心功能）");
    };

    let mut parts = trimmed.split('.');
    let Some(prefix) = parts.next() else {
        return free_status(false, "授权码格式无效：缺少 LDIVE1 前缀");
    };
    let Some(payload_b64) = parts.next() else {
        return free_status(false, "授权码格式无效：应为 LDIVE1.<payload>.<signature>");
    };
    let Some(sig_b64) = parts.next() else {
        return free_status(false, "授权码格式无效：缺少签名段");
    };
    if parts.next().is_some() || prefix != LICENSE_PREFIX {
        return free_status(false, "授权码格式无效：仅支持 LDIVE1.<payload>.<signature>");
    }

    let payload_clean = payload_b64.trim_end_matches('=');
    let sig_clean = sig_b64.trim_end_matches('=');
    if payload_clean.is_empty() || sig_clean.is_empty() {
        return free_status(false, "授权码内容为空");
    }

    let Ok(sig_bytes) = URL_SAFE_NO_PAD.decode(sig_clean) else {
        return free_status(false, "授权码签名 Base64URL 解码失败");
    };
    if sig_bytes.len() != 64 {
        return free_status(false, "授权码签名长度无效");
    }

    let signed_message = format!("{LICENSE_PREFIX}.{payload_clean}");
    let verifier = UnparsedPublicKey::new(&ED25519, public_key.as_slice());
    if verifier
        .verify(signed_message.as_bytes(), &sig_bytes)
        .is_err()
    {
        return free_status(false, "授权码 Ed25519 签名校验失败");
    }

    let Ok(payload_bytes) = URL_SAFE_NO_PAD.decode(payload_clean) else {
        return free_status(false, "授权码载荷 Base64URL 解码失败");
    };
    let Ok(payload) = serde_json::from_slice::<LicensePayload>(&payload_bytes) else {
        return free_status(false, "授权码载荷 JSON 解析失败");
    };

    if let Some(exp) = payload.expires_at_unix
        && now_unix >= exp
    {
        return LicenseStatus {
            tier: LicenseTier::Free,
            valid: false,
            holder: payload.holder,
            expires_at_unix: Some(exp),
            message: format!("授权码已于 Unix 时间 {exp} 过期，已降级为 Free 版"),
            entitlements: LicenseTier::Free.entitlements(),
        };
    }

    let holder = payload
        .holder
        .map(|h| h.trim().to_owned())
        .filter(|h| !h.is_empty());
    let entitlements = payload.tier.entitlements();
    let message = match (&holder, payload.expires_at_unix) {
        (Some(name), Some(_)) => format!("{} 授权有效（持有人：{name}）", payload.tier.label()),
        (Some(name), None) => format!("{} 永久授权有效（持有人：{name}）", payload.tier.label()),
        (None, Some(_)) => format!("{} 授权有效", payload.tier.label()),
        (None, None) => format!("{} 永久授权有效", payload.tier.label()),
    };

    LicenseStatus {
        tier: payload.tier,
        valid: true,
        holder,
        expires_at_unix: payload.expires_at_unix,
        message,
        entitlements,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ring::signature::{Ed25519KeyPair, KeyPair};

    fn test_keypair(seed_byte: u8) -> (Ed25519KeyPair, [u8; 32]) {
        let seed = [seed_byte; 32];
        let kp = Ed25519KeyPair::from_seed_unchecked(&seed).expect("valid 32-byte seed");
        let pub_bytes: [u8; 32] = kp
            .public_key()
            .as_ref()
            .try_into()
            .expect("Ed25519 public key is 32 bytes");
        (kp, pub_bytes)
    }

    fn issue_license(kp: &Ed25519KeyPair, payload: &LicensePayload) -> String {
        let json = serde_json::to_vec(payload).expect("serialize license payload");
        let payload_b64 = URL_SAFE_NO_PAD.encode(json);
        let signing_input = format!("{LICENSE_PREFIX}.{payload_b64}");
        let sig = kp.sign(signing_input.as_bytes());
        let sig_b64 = URL_SAFE_NO_PAD.encode(sig.as_ref());
        format!("{LICENSE_PREFIX}.{payload_b64}.{sig_b64}")
    }

    #[test]
    fn empty_or_missing_license_evaluates_to_valid_free_tier() {
        for raw in [None, Some(""), Some("   \n\t  ")] {
            let status = evaluate_license(raw);
            assert_eq!(status.tier, LicenseTier::Free);
            assert!(status.valid);
            assert_eq!(status.holder, None);
            assert_eq!(status.expires_at_unix, None);
            assert!(!status.entitlements.cloud_routing);
            assert!(!status.entitlements.visual_skills);
            assert!(!status.entitlements.unlimited_history);
            assert!(!status.entitlements.enterprise_policy);
        }
    }

    #[test]
    fn valid_signed_pro_team_and_enterprise_tokens_unlock_entitlements() {
        let (kp, pk) = test_keypair(0x42);
        let now = 1_800_000_000u64;

        let pro_token = issue_license(
            &kp,
            &LicensePayload {
                tier: LicenseTier::Pro,
                holder: Some("Alice Studio".into()),
                expires_at_unix: Some(now + 86_400),
                issued_at_unix: Some(now - 60),
                license_id: Some("lic_pro_001".into()),
            },
        );
        let pro = evaluate_license_with_key_at(Some(&pro_token), &pk, now);
        assert_eq!(pro.tier, LicenseTier::Pro);
        assert!(pro.valid);
        assert_eq!(pro.holder.as_deref(), Some("Alice Studio"));
        assert_eq!(pro.expires_at_unix, Some(now + 86_400));
        assert!(pro.entitlements.cloud_routing);
        assert!(pro.entitlements.visual_skills);
        assert!(pro.entitlements.unlimited_history);
        assert!(!pro.entitlements.enterprise_policy);

        let team_token = issue_license(
            &kp,
            &LicensePayload {
                tier: LicenseTier::Team,
                holder: Some("Ops Team".into()),
                expires_at_unix: None,
                issued_at_unix: Some(now),
                license_id: None,
            },
        );
        let team = evaluate_license_with_key_at(Some(&team_token), &pk, now);
        assert_eq!(team.tier, LicenseTier::Team);
        assert!(team.valid);
        assert_eq!(team.expires_at_unix, None);
        assert!(team.entitlements.cloud_routing);
        assert!(!team.entitlements.enterprise_policy);

        let ent_token = issue_license(
            &kp,
            &LicensePayload {
                tier: LicenseTier::Enterprise,
                holder: Some("Acme Corp".into()),
                expires_at_unix: Some(now + 365 * 86_400),
                issued_at_unix: Some(now),
                license_id: Some("lic_ent_99".into()),
            },
        );
        let ent = evaluate_license_with_key_at(Some(&ent_token), &pk, now);
        assert_eq!(ent.tier, LicenseTier::Enterprise);
        assert!(ent.valid);
        assert!(ent.entitlements.enterprise_policy);
        assert!(ent.entitlements.cloud_routing);
    }

    #[test]
    fn expired_tampered_wrong_key_and_malformed_tokens_downgrade_to_invalid_free() {
        let (kp, pk) = test_keypair(0x11);
        let (_, other_pk) = test_keypair(0x22);
        let now = 1_800_000_000u64;

        // Expired token
        let expired_token = issue_license(
            &kp,
            &LicensePayload {
                tier: LicenseTier::Pro,
                holder: Some("Expired User".into()),
                expires_at_unix: Some(now),
                issued_at_unix: Some(now - 3600),
                license_id: None,
            },
        );
        let expired = evaluate_license_with_key_at(Some(&expired_token), &pk, now);
        assert_eq!(expired.tier, LicenseTier::Free);
        assert!(!expired.valid);
        assert_eq!(expired.expires_at_unix, Some(now));
        assert!(!expired.entitlements.cloud_routing);

        // Valid token verified against the wrong public key
        let valid_token = issue_license(
            &kp,
            &LicensePayload {
                tier: LicenseTier::Enterprise,
                holder: Some("Legit".into()),
                expires_at_unix: Some(now + 3600),
                issued_at_unix: Some(now),
                license_id: None,
            },
        );
        let wrong_key = evaluate_license_with_key_at(Some(&valid_token), &other_pk, now);
        assert_eq!(wrong_key.tier, LicenseTier::Free);
        assert!(!wrong_key.valid);

        // Tampered payload
        let parts: Vec<&str> = valid_token.split('.').collect();
        let mut tampered_payload = URL_SAFE_NO_PAD.decode(parts[1]).unwrap();
        tampered_payload[0] ^= 0x01;
        let tampered = format!(
            "{LICENSE_PREFIX}.{}.{}",
            URL_SAFE_NO_PAD.encode(tampered_payload),
            parts[2]
        );
        let tampered_res = evaluate_license_with_key_at(Some(&tampered), &pk, now);
        assert_eq!(tampered_res.tier, LicenseTier::Free);
        assert!(!tampered_res.valid);

        // Tampered signature
        let mut tampered_sig = URL_SAFE_NO_PAD.decode(parts[2]).unwrap();
        tampered_sig[10] ^= 0xFF;
        let bad_sig = format!(
            "{LICENSE_PREFIX}.{}.{}",
            parts[1],
            URL_SAFE_NO_PAD.encode(tampered_sig)
        );
        let bad_sig_res = evaluate_license_with_key_at(Some(&bad_sig), &pk, now);
        assert_eq!(bad_sig_res.tier, LicenseTier::Free);
        assert!(!bad_sig_res.valid);

        // Malformed strings
        for bad in [
            "invalid",
            "LDIVE2.abc.def",
            "LDIVE1.abc",
            "LDIVE1.abc.def.ghi",
            "LDIVE1..AAAA",
            "LDIVE1.not-base64!.!!!",
        ] {
            let res = evaluate_license_with_key_at(Some(bad), &pk, now);
            assert_eq!(res.tier, LicenseTier::Free, "expected Free for `{bad}`");
            assert!(!res.valid, "expected invalid for `{bad}`");
        }
    }
}
