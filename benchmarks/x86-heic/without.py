"""without.py FUNCTION DIR: removes the multiversion attribute of a function, to measure what it brings."""
import pathlib
import re
import sys

name, root = sys.argv[1:]
attribute = r"#\[cfg_attr\(\s*target_arch = \"x86_64\",\s*multiversion::multiversion\([^\n]*\)\)?\s*\)\]\s*"
found = 0
for path in pathlib.Path(root).rglob("*.rs"):
    text, n = re.subn(
        attribute + r"((?:#\[[^\n]*\]\s*)*(?:pub(?:\([a-z]+\))? )?fn " + name + r"\b)", r"\1", path.read_text()
    )
    if n:
        path.write_text(text)
        found += n
assert found == 1, found
