"""Copies workbooks without the results of their formulas, so that the next app calculates them.

uncalculated.py <from> <to>
"""

import pathlib
import re
import sys
import zipfile

source, target = map(pathlib.Path, sys.argv[1:])
target.mkdir(parents=True, exist_ok=True)
for path in source.glob("*.xlsx"):
    with zipfile.ZipFile(path) as old, zipfile.ZipFile(target / path.name, "w") as new:
        for name in old.namelist():
            data = old.read(name)
            if name.startswith("xl/worksheets/") and name.endswith(".xml"):
                data = re.sub(rb"(</f>|<f[^>]*/>)<v[^>]*>[^<]*</v>", rb"\1", data)
            new.writestr(name, data)
