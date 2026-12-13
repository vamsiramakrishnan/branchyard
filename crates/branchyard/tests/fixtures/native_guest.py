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
        # A host scratch directory can itself live under /workspace. Preserve
        # the injected host paths (agent and Pod UID) and map guest roots once.
        host = [re.escape(str(self.root)) + r"(?=/|$)"]
        agent = self.root / "host-agent"
        if agent.is_file():
            host.append(re.escape(agent.read_text()) + r"(?![\w.\-/])")
        guest = r"(?<![\w.\-/])/(?P<guest>tools|branchyard/home|workspace)(?![\w.\-])"
        paths = re.compile("|".join([*host, guest]))

        def translate_root(match: re.Match[str]) -> str:
            if not match["guest"]:
                return match[0]
            return str(self.root / Path(match[0]).name)

        return [paths.sub(translate_root, arg) for arg in command]
