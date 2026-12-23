#!/usr/bin/env python3
"""Render Scoop and WinGet manifests pinned to a Landdive Windows release."""

from __future__ import annotations

import argparse
import datetime as dt
import json
import re
import sys
from pathlib import Path

REPO_URL = "https://github.com/JonePoon/landdive"
PACKAGE_ID = "JonePoon.Landdive"
PUBLISHER = "Landdive"
INNO_PRODUCT_CODE = "{B95218DE-FC31-492F-9FEE-72120A4F50EB}_is1"
WINGET_SCHEMA_VERSION = "1.10.0"
SHA256_RE = re.compile(r"^[0-9a-fA-F]{64}$")


def validate_sha256(value: str, label: str) -> str:
    if not SHA256_RE.match(value):
        raise ValueError(f"{label} must be a 64-character hex SHA-256 digest, got: {value!r}")
    return value


def render_scoop_manifest(tag: str, version: str, zip_sha256: str) -> str:
    zip_url = f"{REPO_URL}/releases/download/{tag}/Landdive-{tag}-windows-x86_64.zip"
    manifest = {
        "version": version,
        "description": (
            "Landdive (LDive) - Windows-native multi-LLM visual desktop agent "
            "and click-through ink overlay"
        ),
        "homepage": REPO_URL,
        "license": "MIT",
        "architecture": {
            "64bit": {
                "url": zip_url,
                "hash": zip_sha256.lower(),
            }
        },
        "bin": "landdive.exe",
        "shortcuts": [["landdive.exe", "Landdive"]],
        "checkver": "github",
        "autoupdate": {
            "architecture": {
                "64bit": {
                    "url": (
                        f"{REPO_URL}/releases/download/v$version/"
                        "Landdive-v$version-windows-x86_64.zip"
                    )
                }
            },
            "hash": {
                "url": "$baseurl/SHA256SUMS",
            },
        },
    }
    return json.dumps(manifest, indent=2) + "\n"


def render_winget_manifests(
    tag: str,
    version: str,
    installer_sha256: str,
    release_date: str,
) -> dict[str, str]:
    installer_url = f"{REPO_URL}/releases/download/{tag}/Landdive-{version}-x86_64-setup.exe"
    sha_upper = installer_sha256.upper()

    version_yaml = (
        f"# yaml-language-server: $schema=https://aka.ms/winget-manifest.version."
        f"{WINGET_SCHEMA_VERSION}.schema.json\n"
        f"PackageIdentifier: {PACKAGE_ID}\n"
        f"PackageVersion: {version}\n"
        f"DefaultLocale: en-US\n"
        f"ManifestType: version\n"
        f"ManifestVersion: {WINGET_SCHEMA_VERSION}\n"
    )

    installer_yaml = (
        f"# yaml-language-server: $schema=https://aka.ms/winget-manifest.installer."
        f"{WINGET_SCHEMA_VERSION}.schema.json\n"
        f"PackageIdentifier: {PACKAGE_ID}\n"
        f"PackageVersion: {version}\n"
        f"InstallerType: inno\n"
        f"UpgradeBehavior: install\n"
        f"Commands:\n"
        f"  - landdive\n"
        f"ReleaseDate: {release_date}\n"
        f"AppsAndFeaturesEntries:\n"
        f"  - DisplayName: Landdive\n"
        f"    Publisher: {PUBLISHER}\n"
        f"    DisplayVersion: {version}\n"
        f"    ProductCode: '{INNO_PRODUCT_CODE}'\n"
        f"Installers:\n"
        f"  - Architecture: x64\n"
        f"    Scope: user\n"
        f"    InstallerUrl: {installer_url}\n"
        f"    InstallerSha256: {sha_upper}\n"
        f"    InstallerSwitches:\n"
        f"      Custom: /CURRENTUSER\n"
        f"  - Architecture: x64\n"
        f"    Scope: machine\n"
        f"    InstallerUrl: {installer_url}\n"
        f"    InstallerSha256: {sha_upper}\n"
        f"    InstallerSwitches:\n"
        f"      Custom: /ALLUSERS\n"
        f"ManifestType: installer\n"
        f"ManifestVersion: {WINGET_SCHEMA_VERSION}\n"
    )

    locale_yaml = (
        f"# yaml-language-server: $schema=https://aka.ms/winget-manifest.defaultLocale."
        f"{WINGET_SCHEMA_VERSION}.schema.json\n"
        f"PackageIdentifier: {PACKAGE_ID}\n"
        f"PackageVersion: {version}\n"
        f"PackageLocale: en-US\n"
        f"Publisher: {PUBLISHER}\n"
        f"PublisherUrl: {REPO_URL}\n"
        f"PublisherSupportUrl: {REPO_URL}/issues\n"
        f"PackageName: Landdive\n"
        f"PackageUrl: {REPO_URL}\n"
        f"License: MIT\n"
        f"LicenseUrl: {REPO_URL}/blob/main/LICENSE\n"
        f"ShortDescription: Windows-native multi-LLM visual desktop agent and click-through ink overlay\n"
        f"Description: |-\n"
        f"  Landdive (LDive) is a single-binary native Rust desktop agent for Windows 10/11.\n"
        f"  It connects to OpenAI-compatible, Anthropic Claude, Google Gemini, Gemini Live,\n"
        f"  and local Ollama/LM Studio vision models, combines Win32 UI Automation element\n"
        f"  grounding with a transparent click-through ink annotation overlay, protects API\n"
        f"  keys with Windows DPAPI encryption, and enforces Drive/Guide/Dry-run safety modes.\n"
        f"Tags:\n"
        f"  - ai\n"
        f"  - desktop-agent\n"
        f"  - computer-use\n"
        f"  - multi-llm\n"
        f"  - overlay\n"
        f"  - windows\n"
        f"ReleaseNotesUrl: {REPO_URL}/releases/tag/{tag}\n"
        f"ManifestType: defaultLocale\n"
        f"ManifestVersion: {WINGET_SCHEMA_VERSION}\n"
    )

    return {
        f"{PACKAGE_ID}.yaml": version_yaml,
        f"{PACKAGE_ID}.installer.yaml": installer_yaml,
        f"{PACKAGE_ID}.locale.en-US.yaml": locale_yaml,
    }


def main() -> int:
    parser = argparse.ArgumentParser(
        description="Render Scoop and WinGet manifests for a Landdive Windows release."
    )
    parser.add_argument("--tag", required=True, help="Release tag (e.g. v0.14.0)")
    parser.add_argument(
        "--zip-sha256", required=True, help="SHA-256 of the portable Windows zip archive"
    )
    parser.add_argument(
        "--installer-sha256", required=True, help="SHA-256 of the Windows Inno Setup installer"
    )
    parser.add_argument(
        "--scoop-out", required=True, type=Path, help="Output path for landdive.json"
    )
    parser.add_argument(
        "--winget-dir", required=True, type=Path, help="Output directory for WinGet manifest YAMLs"
    )
    parser.add_argument(
        "--release-date",
        default=dt.date.today().isoformat(),
        help="Release date in YYYY-MM-DD format (default: today)",
    )
    args = parser.parse_args()

    if not args.tag.startswith("v"):
        raise ValueError(f"--tag must start with 'v', got: {args.tag!r}")
    version = args.tag[1:]
    zip_sha = validate_sha256(args.zip_sha256, "--zip-sha256")
    installer_sha = validate_sha256(args.installer_sha256, "--installer-sha256")
    dt.date.fromisoformat(args.release_date)

    args.scoop_out.parent.mkdir(parents=True, exist_ok=True)
    args.scoop_out.write_text(
        render_scoop_manifest(args.tag, version, zip_sha),
        encoding="utf-8",
    )

    args.winget_dir.mkdir(parents=True, exist_ok=True)
    for filename, content in render_winget_manifests(
        args.tag, version, installer_sha, args.release_date
    ).items():
        (args.winget_dir / filename).write_text(content, encoding="utf-8")

    return 0


if __name__ == "__main__":
    sys.exit(main())
