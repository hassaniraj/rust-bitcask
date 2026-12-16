from pathlib import Path
import base64
import gzip
import hashlib

FILES = {
    "src/db.rs": (["src_db.rs.00", "src_db.rs.01", "src_db.rs.02", "src_db.rs.03", "src_db.rs.04"], "ba0a794fa772546c9c75263eae67e0d31d87ef6d1d00efe180d7a4200365ffe2"),
    "src/lib.rs": (["src_lib.rs.00", "src_lib.rs.01", "src_lib.rs.02"], "ebda6f03f4a2c5080a57b694868a8f44b33fa7ab45bc2e549c2162c699dfd8d1"),
    "src/metadata.rs": (["src_metadata.rs.00", "src_metadata.rs.01"], "b4129c20625583c38839c3d2861242ab9b5517d177681f70931e80d0b1759ebe"),
    "src/record.rs": (["src_record.rs.00", "src_record.rs.01"], "abf26880089045650903833749939a2dea90fa6a5a6d19f8648fbabe9f74d004"),
    "LICENSE": (["LICENSE.00", "LICENSE.01", "LICENSE.02"], "cfc7749b96f63bd31c3c42b5c471bf756814053e847c10f3eb003417bc523d30"),
    "VERIFICATION.md": (["VERIFICATION.md.00"], "07bc2d29eefacd8f7375eb1ef971fbbe36a3ad1feb9dded463bf4c7fbdfa427d"),
}

root = Path(".")
payload_dir = root / ".bootstrap"
for destination, (chunks, expected_hash) in FILES.items():
    encoded = "".join((payload_dir / chunk).read_text(encoding="ascii").strip() for chunk in chunks)
    raw = gzip.decompress(base64.b64decode(encoded, validate=True))
    actual_hash = hashlib.sha256(raw).hexdigest()
    if actual_hash != expected_hash:
        raise SystemExit(f"SHA-256 mismatch for {destination}: {actual_hash}")
    target = root / destination
    target.parent.mkdir(parents=True, exist_ok=True)
    target.write_bytes(raw)
    print(f"restored {destination}: {len(raw)} bytes, SHA-256 {actual_hash}")
