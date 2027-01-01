"""Render installer disclosures from the packaged client's offline model registry."""

import argparse
import hashlib
import json
import plistlib
import subprocess
import xml.etree.ElementTree as ET
from pathlib import Path

from bundled_model import ROOT, locked_model


def render(platform, consent, destination):
    """Write the native installer's terms and the digest its consent action passes."""
    if platform == "windows":
        root = ET.Element("Include", xmlns="http://wixtoolset.org/schemas/v4/wxs")
        for variable, key in (
            ("ModelName", "name"),
            ("ModelLicense", "license"),
            ("ModelLicenseUrl", "license_url"),
            ("ModelTerms", "terms"),
            ("ModelTermsDigest", "terms_sha256"),
        ):
            ET.SubElement(
                root, "Variable", Name=variable, Type="string", Value=consent[key]
            )
        ET.ElementTree(root).write(destination / "ModelConsent.wxi", encoding="utf-8")
    elif platform == "dmg":
        (destination / "ModelConsent.plist").write_bytes(plistlib.dumps(consent))
    else:
        distribution = ET.parse(ROOT / "packaging/macos/pkg/Distribution.xml")
        choice = distribution.find("choice[@id='tsumugi']")
        choice.set("description", consent["name"] + "\n" + consent["terms"])
        distribution.write(destination / "Distribution.xml", encoding="utf-8")
        (destination / "terms.sha256").write_text(
            consent["terms_sha256"], encoding="ascii"
        )
        (destination / "Tsumugi.txt").write_text(
            consent["name"] + "\n\n" + consent["terms"], encoding="utf-8"
        )


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("platform", choices=["windows", "dmg", "pkg"])
    parser.add_argument("client", type=Path)
    parser.add_argument("destination", type=Path)
    args = parser.parse_args()
    consent = json.loads(
        subprocess.check_output([args.client, "models", "bundled-terms"])
    )
    digest = hashlib.sha256(consent["terms"].encode()).hexdigest()
    if digest != consent["terms_sha256"] or digest != locked_model()["terms_sha256"]:
        raise ValueError("Packaged model terms do not match the release lock")
    render(args.platform, consent, args.destination)
