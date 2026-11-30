#!/usr/bin/env python3
"""Sign a built AppImage for the in-app updater, or verify its signature (platform decision 0054).

OpenSSL signs with a private key at a path you give; this tool never reads, copies or prints the key.
Run `sign` where the release key is kept, not on the build host. The release key is not the pack
publisher key (protocol ADR-004): `sign` refuses any key in the bundled pack keyring.

  sign_release.py sign   OneHundo-x86_64.AppImage --version 0.1.5 --key-id <id> --private-key <path>
  sign_release.py verify OneHundo-x86_64.AppImage --public-key <hex>

`sign` writes <AppImage>.sig.json beside the file.
"""

import argparse
import hashlib
import json
import re
import subprocess
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
DOMAIN = b"onehundo:release:v1\0"
SPKI = bytes.fromhex("302a300506032b6570032100")
SIGNED = ("filename", "sha256", "size_bytes", "version")


def message(record: dict) -> bytes:
    # Four plain ASCII fields: sorted compact JSON is their RFC 8785 form.
    body = {field: record[field] for field in SIGNED}
    return DOMAIN + json.dumps(body, sort_keys=True, separators=(",", ":"), ensure_ascii=True).encode()


def describe(path: Path, version: str) -> dict:
    data = path.read_bytes()
    if not re.fullmatch(r"\d+\.\d+\.\d+", version, re.ASCII):
        raise SystemExit("the version must be X.Y.Z")
    if not re.fullmatch(r"[A-Za-z0-9._-]+", path.name, re.ASCII):
        raise SystemExit("unexpected file name")
    return {"version": version, "filename": path.name, "size_bytes": len(data), "sha256": hashlib.sha256(data).hexdigest()}


def openssl_verify(public: bytes, msg: bytes, sig: bytes) -> bool:
    with tempfile.TemporaryDirectory() as td:
        pub, m, s = Path(td, "pub"), Path(td, "m"), Path(td, "s")
        pub.write_bytes(SPKI + public), m.write_bytes(msg), s.write_bytes(sig)
        args = ["openssl", "pkeyutl", "-verify", "-pubin", "-keyform", "DER", "-inkey", pub, "-rawin", "-in", m, "-sigfile", s]
        return subprocess.run(args, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL).returncode == 0


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = parser.add_subparsers(dest="command", required=True)
    sign = sub.add_parser("sign")
    sign.add_argument("appimage", type=Path)
    sign.add_argument("--version", required=True)
    sign.add_argument("--key-id", required=True)
    sign.add_argument("--private-key", required=True, type=Path)
    verify = sub.add_parser("verify")
    verify.add_argument("appimage", type=Path)
    verify.add_argument("--public-key", required=True, help="64 lowercase hex characters")
    args = parser.parse_args()
    sig_file = args.appimage.with_name(args.appimage.name + ".sig.json")

    if args.command == "verify":
        stored = json.loads(sig_file.read_text(encoding="utf-8"))
        actual = describe(args.appimage, stored["version"])
        if any(stored[field] != actual[field] for field in SIGNED):
            raise SystemExit("the signature file does not describe this AppImage")
        if not openssl_verify(bytes.fromhex(args.public_key), message(actual), bytes.fromhex(stored["signature"])):
            raise SystemExit("the signature is wrong")
        print(f"OK: {actual['filename']} {actual['version']} signed by {stored['key_id']}")
        return

    record = describe(args.appimage, args.version)
    if not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9._:-]{0,127}", args.key_id, re.ASCII):
        raise SystemExit("invalid key id")
    der = subprocess.check_output(["openssl", "pkey", "-in", args.private_key, "-pubout", "-outform", "DER"])
    if len(der) != 44 or not der.startswith(SPKI):
        raise SystemExit("the private key must be an Ed25519 key")
    public = der[-32:]
    packs = json.loads((ROOT / "daemon/packs/trusted-keys.json").read_text(encoding="utf-8"))["keys"]
    if any(k["public_key"] == public.hex() or k["key_id"] == args.key_id for k in packs):
        raise SystemExit("that is the pack publisher key; it signs packs only (protocol ADR-004)")
    with tempfile.TemporaryDirectory() as td:
        m, s = Path(td, "m"), Path(td, "s")
        m.write_bytes(message(record))
        subprocess.run(["openssl", "pkeyutl", "-sign", "-rawin", "-inkey", args.private_key, "-in", m, "-out", s], check=True)
        signature = s.read_bytes()
    if not openssl_verify(public, message(record), signature):
        raise SystemExit("the new signature did not verify; nothing was written")
    sig_file.write_text(json.dumps({**record, "key_id": args.key_id, "signature": signature.hex()}, indent=2) + "\n", encoding="utf-8")
    print(f"Wrote {sig_file} (public key {public.hex()})")


if __name__ == "__main__":
    sys.exit(main())
