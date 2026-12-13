"""Guest paths for the local, simulated Docker and kubectl command fixtures."""

import re
import shutil
from pathlib import Path


class NativeGuest:
    def __init__(self, root: Path) -> None:
        self.root = root

    def reset(self) -> None:
        for name in ("workspace", "home", "tools"):
            path = self.root / name
            if path.exists():
                shutil.rmtree(path)
            path.mkdir()

    def translate(self, command: list[str]) -> list[str]:
        return [
            re.sub(r"(?<![\w.\-/])/tools(?![\w.\-])", str(self.root / "tools"), arg)
            .replace("/branchyard/home", str(self.root / "home"))
            .replace("/workspace", str(self.root / "workspace"))
            for arg in command
        ]
