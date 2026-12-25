"""Write the two-entry PFS0 in the order required by both update validators."""
from pathlib import Path
from struct import pack
from sys import argv

main = Path("build/exefs/main").read_bytes()
meta = Path("build/exefs/main.npdm").read_bytes()
if not main.startswith(b"NSO0") or not meta.startswith(b"META"):
    raise SystemExit("invalid executable or NPDM")
header = (
    pack("<4sIII", b"PFS0", 2, 32, 0)
    + pack("<QQII", 0, len(main), 0, 0)
    + pack("<QQII", len(main), len(meta), 5, 0)
    + b"main\0main.npdm\0".ljust(32, b"\0")
)
assert len(header) == 96
Path(argv[1]).write_bytes(header + main + meta)
