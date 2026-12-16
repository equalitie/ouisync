"""Version of the Python packages, used by `[tool.hatch.version]` in their `pyproject.toml`.

It's the version of the rust library (from the top-level Cargo.toml), followed by the pre-release
suffix if the OUISYNC_PRE_RELEASE environment variable is set. Its value has the same form as the
`ouisync.preRelease` property of the Kotlin bindings (`rc.<N>`) and is converted to the Python
format (e.g. `rc.1` makes the version `1.2.3rc1`). Set by the release workflow when building release
candidates.
"""

import os
import re
from pathlib import Path

_CARGO_MANIFEST = Path(__file__).resolve().parents[2] / "Cargo.toml"


def get_version() -> str:
    match = re.search(r'^version = "([^"]+)"', _CARGO_MANIFEST.read_text(), re.MULTILINE)
    if match is None:
        raise ValueError(f"version not found in {_CARGO_MANIFEST}")

    version = match.group(1)

    pre_release = os.environ.get("OUISYNC_PRE_RELEASE")
    if pre_release:
        match = re.fullmatch(r"rc\.([1-9][0-9]*)", pre_release)
        if match is None:
            raise ValueError(
                f"invalid OUISYNC_PRE_RELEASE '{pre_release}' (expected rc.<N>, e.g. rc.1)"
            )

        version += f"rc{match.group(1)}"

    return version
