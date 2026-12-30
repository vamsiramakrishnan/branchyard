"""Exercise the distribution archives (`tools/package.py`) as delivered:
extracted outside the checkout, installed with the shipped installer, and
run with the shipped launcher / imported as the shipped module. See
`docs/distribution.md`.
"""

import importlib.metadata
import importlib.util
import json
import os
import re
import shlex
import shutil
import stat
import subprocess
import sys
import tarfile
import tempfile
import tomllib
import unittest
import zipfile
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parents[1]

spec = importlib.util.spec_from_file_location("package", ROOT / "tools/package.py")
assert spec is not None and spec.loader is not None
package = importlib.util.module_from_spec(spec)
spec.loader.exec_module(package)
release_version = package.release_version


class ArchiveTests(unittest.TestCase):
    """`tools/package.py`'s archives, without touching the checkout."""

    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)

    def test_archives_are_reproducible_and_complete(self):
        first = package.build(self.root / "one")
        second = package.build(self.root / "two")
        self.assertEqual(len(first), 4)
        for a, b in zip(first, second, strict=True):
            self.assertEqual(a.name, b.name)
            self.assertEqual(a.read_bytes(), b.read_bytes(), f"{a.name} is not reproducible")
            with zipfile.ZipFile(a) as archive:
                root_name = archive.namelist()[0].split("/", 1)[0]
                manifest = json.loads(archive.read(f"{root_name}/MANIFEST.sha256.json"))
                self.assertEqual(
                    set(archive.namelist()),
                    {f"{root_name}/{name}" for name in manifest} | {f"{root_name}/MANIFEST.sha256.json"},
                )
                for name, digest in manifest.items():
                    import hashlib

                    self.assertEqual(hashlib.sha256(archive.read(f"{root_name}/{name}")).hexdigest(), digest)

    def test_plugin_archive_carries_every_harness_file_and_install_manifest(self):
        plugin = package.build(self.root / "dist")[0]
        with zipfile.ZipFile(plugin) as archive:
            names = set(archive.namelist())
            for sub in ["harnesses", "install"]:
                files = [p for p in (package.PLUGIN / sub).rglob("*") if p.is_file()]
                self.assertTrue(files, sub)
                for path in files:
                    name = "branchyard/" + path.relative_to(package.PLUGIN).as_posix()
                    self.assertIn(name, names)
                    self.assertEqual(archive.read(name), path.read_bytes(), name)
            # Every file a manifest installs is in the archive.
            for manifest in sorted((package.PLUGIN / "install").glob("*.toml")):
                data = tomllib.loads(manifest.read_text())
                self.assertEqual(data["harness"], manifest.stem)
                for entry in data.get("file", []):
                    source = "branchyard/" + entry["from"]
                    self.assertTrue(
                        source in names or any(n.startswith(source + "/") for n in names),
                        f"{manifest.name}: {entry['from']}",
                    )

    def test_executable_files_stay_executable(self):
        source = self.root / "src"
        (source / "bin").mkdir(parents=True)
        (source / "bin/hook.sh").write_text("#!/bin/sh\n")
        (source / "bin/hook.sh").chmod(0o755)
        (source / "plain.json").write_text("{}\n")
        files = package.inputs(source)
        package.archive(self.root / "a.zip", files, "x", frozenset(package.executables(source)))
        with zipfile.ZipFile(self.root / "a.zip") as archive:
            modes = {i.filename: i.external_attr >> 16 for i in archive.infolist()}
        self.assertEqual(modes["x/bin/hook.sh"], 0o100755)
        self.assertEqual(modes["x/plain.json"], 0o100644)

    def test_plugin_archive_bundles_the_same_skill_bytes_as_the_standalone_one(self):
        plugin, skill, setup_skill, _sdk = package.build(self.root / "dist")
        with zipfile.ZipFile(plugin) as plugin_zip:
            for archive, source, name in [
                (skill, package.SKILL, "delegate"),
                (setup_skill, package.SETUP_SKILL, "setup"),
            ]:
                with zipfile.ZipFile(archive) as skill_zip:
                    inputs = package.inputs(source)
                    self.assertIn("SKILL.md", inputs)
                    for path, data in inputs.items():
                        self.assertEqual(plugin_zip.read(f"branchyard/skills/{name}/{path}"), data)
                        self.assertEqual(skill_zip.read(f"{name}/{path}"), data)
            # The slash commands and the hooks ship in the plugin.
            for name in ("commands/setup.md", "commands/status.md", "commands/wait.md", "hooks/hooks.json"):
                self.assertIn(f"branchyard/{name}", plugin_zip.namelist())

    def test_sdk_archive_matches_its_source(self):
        *_archives, sdk = package.build(self.root / "dist")
        with zipfile.ZipFile(sdk) as sdk_zip:
            for path, data in package.inputs(package.SDK).items():
                self.assertEqual(sdk_zip.read(f"branchyard-sdk/{path}"), data)

    def scratch_checkout(self) -> Path:
        """A copy of the manifests `build` checks, which `package` reads until the test ends.
        A test breaks this one: other checks read the checkout's own manifests at the same time."""
        root = self.root / "checkout"
        manifests = [(package.PLUGIN / host).relative_to(ROOT) for host in package.HOST_MANIFESTS]
        for name in [Path("Cargo.toml"), package.MARKETPLACE.relative_to(ROOT), *manifests]:
            (root / name).parent.mkdir(parents=True, exist_ok=True)
            (root / name).write_bytes((ROOT / name).read_bytes())
        plugin, marketplace = (root / path.relative_to(ROOT) for path in (package.PLUGIN, package.MARKETPLACE))
        for name, value in (("ROOT", root), ("PLUGIN", plugin), ("MARKETPLACE", marketplace)):
            patch = mock.patch.object(package, name, value)
            patch.start()
            self.addCleanup(patch.stop)
        return root

    def test_manifests_must_match_the_workspace_version(self):
        self.scratch_checkout()
        path = package.PLUGIN / ".codex-plugin/plugin.json"
        path.write_text(json.dumps({**json.loads(path.read_text()), "version": "9.9.9"}))
        with self.assertRaisesRegex(ValueError, r"^\.codex-plugin/plugin\.json's name and version must be"):
            package.build(self.root / "broken")

    def test_the_marketplace_must_list_the_plugin_at_the_workspace_version(self):
        self.scratch_checkout()
        original = package.MARKETPLACE.read_text()
        for field, value in (("version", "9.9.9"), ("source", "./plugins/elsewhere")):
            broken = json.loads(original)
            broken["plugins"][0][field] = value
            package.MARKETPLACE.write_text(json.dumps(broken))
            with self.assertRaisesRegex(ValueError, r"^\.claude-plugin/marketplace\.json must name an owner"):
                package.build(self.root / "broken")

    def test_the_sdk_version_must_match_the_workspace_version(self):
        with mock.patch.object(package, "sdk_version", return_value="9.9.9"), self.assertRaises(ValueError) as raised:
            package.build(self.root / "broken")
        self.assertIn("pyproject.toml", str(raised.exception))

    def test_build_leftovers_are_not_packaged(self):
        tree = self.root / "tree"
        for name in ["mod.py", "build/lib/mod.py", "mod.egg-info/PKG-INFO", "__pycache__/mod.cpython-312.pyc"]:
            (tree / name).parent.mkdir(parents=True, exist_ok=True)
            (tree / name).write_text("x")
        self.assertEqual(list(package.inputs(tree)), ["mod.py"])


class SdkProjectTests(unittest.TestCase):
    """`sdk/python/pyproject.toml`: what `pip install ./sdk/python` builds."""

    def setUp(self):
        self.project = tomllib.loads((package.SDK / "pyproject.toml").read_text())

    def test_it_names_every_module_at_the_workspace_version_with_no_dependencies(self):
        workspace = tomllib.loads((ROOT / "Cargo.toml").read_text())["workspace"]["package"]
        project = self.project["project"]
        self.assertEqual(project["name"], "branchyard")
        # The workspace version, as Python spells it (0.1.0-rc.1 is 0.1.0rc1).
        self.assertEqual(project["version"], release_version.pep440(workspace["version"]))
        # An SPDX expression: setuptools 77 reads it, and deprecates the table form.
        self.assertEqual(project["license"], workspace["license"])
        self.assertEqual(self.project["build-system"]["requires"], ["setuptools>=77"])
        self.assertEqual(project["dependencies"], [])
        # ruff.toml holds the modules to 3.9's syntax; the floor says the same.
        self.assertEqual(project["requires-python"], ">=3.9")
        self.assertEqual(self.project["build-system"]["build-backend"], "setuptools.build_meta")
        modules = sorted(path.stem for path in package.SDK.glob("*.py"))
        self.assertEqual(sorted(self.project["tool"]["setuptools"]["py-modules"]), modules)

    def test_it_has_a_readme_urls_and_classifiers_for_a_package_index(self):
        project = self.project["project"]
        self.assertEqual(project["readme"], "README.md")
        readme = (package.SDK / "README.md").read_text()
        # The README is read away from the checkout (an index shows it): its links are absolute.
        self.assertNotRegex(readme, r"\]\((?!https?://|#)")
        for needle in (
            "pip install ./sdk/python",
            "cargo install --locked --path crates/branchyard-cli",
            "Client.local",
        ):
            self.assertIn(needle, readme)
        self.assertEqual(sorted(project["urls"]), ["Documentation", "Homepage", "Issues", "Source"])
        self.assertTrue(all(url.startswith("https://github.com/") for url in project["urls"].values()))
        classifiers = project["classifiers"]
        self.assertIn("Programming Language :: Python :: 3.9", classifiers)
        self.assertNotIn("Typing :: Typed", classifiers, "a single-file module cannot carry py.typed")

    def test_setuptools_builds_it_from_the_extracted_archive(self):
        if importlib.util.find_spec("setuptools") is None:
            self.skipTest("setuptools is not installed; pip install ./sdk/python needs it, or network to fetch it")
        installed = importlib.metadata.version("setuptools")
        if int(installed.split(".")[0]) < 77:
            self.skipTest(f"setuptools {installed} cannot read an SPDX license; pip fetches 77 or later to build it")
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            *_archives, sdk = package.build(root / "dist")
            with zipfile.ZipFile(sdk) as archive:
                archive.extractall(root / "extracted")
            # The source distribution, as pip builds it before the wheel:
            # setuptools reads the project and collects both modules. The
            # wheel step is left out: some distributions' patched setuptools
            # cannot build one on every Python they ship.
            built = subprocess.run(
                [
                    sys.executable,
                    "-c",
                    "import sys, setuptools.build_meta as b; print(b.build_sdist(sys.argv[1]))",
                    str(root / "sdist"),
                ],
                cwd=root / "extracted/branchyard-sdk",
                capture_output=True,
                text=True,
            )
            self.assertEqual(built.returncode, 0, built.stderr[-2000:])
            version = self.project["project"]["version"]
            name = built.stdout.strip().splitlines()[-1]
            self.assertEqual(name, f"branchyard-{version}.tar.gz")
            with tarfile.open(root / "sdist" / name) as sdist:
                sdist.extractall(root / "unpacked", filter="data")
            unpacked = root / "unpacked" / f"branchyard-{version}"
            for module in ["branchyard.py", "branchyard_client.py"]:
                self.assertEqual((unpacked / module).read_bytes(), (package.SDK / module).read_bytes())
            info = (unpacked / "PKG-INFO").read_text()
            self.assertIn(f"Version: {version}", info)
            self.assertIn("Requires-Python: >=3.9", info)
            # The README is the long description, and the URLs and classifiers are metadata.
            self.assertEqual((unpacked / "README.md").read_bytes(), (package.SDK / "README.md").read_bytes())
            self.assertIn("Description-Content-Type: text/markdown", info)
            self.assertIn("Project-URL: Documentation, https://github.com/", info)
            self.assertIn("Classifier: Programming Language :: Python :: 3.9", info)
            self.assertIn("# Branchyard for Python", info)
            # Both modules import from what was built, nothing from the checkout.
            code = f"import sys; sys.path.insert(0, {str(unpacked)!r}); import branchyard, branchyard_client"
            imported = subprocess.run([sys.executable, "-I", "-c", code], capture_output=True, text=True)
            self.assertEqual(imported.returncode, 0, imported.stderr)


class ClaudeCodePluginTests(unittest.TestCase):
    """The Claude Code marketplace, hooks and commands, as files: no
    Claude Code here, so a live `/plugin install` is the final check."""

    def test_the_marketplace_lists_the_plugin_directory(self):
        marketplace = json.loads(package.MARKETPLACE.read_text())
        self.assertEqual(marketplace["name"], "branchyard")
        self.assertTrue(marketplace["owner"]["name"])
        (entry,) = marketplace["plugins"]
        manifest = json.loads((ROOT / entry["source"] / ".claude-plugin/plugin.json").read_text())
        self.assertEqual(entry["name"], manifest["name"])
        self.assertEqual(entry["version"], manifest["version"])
        self.assertTrue(entry["description"])

    def test_hooks_run_by_hook_only_when_by_is_installed(self):
        hooks = json.loads((package.PLUGIN / "hooks/hooks.json").read_text())["hooks"]
        events = {"SessionStart": "session-start", "UserPromptSubmit": "user-prompt-submit"}
        self.assertEqual(set(hooks), set(events))
        empty = tempfile.TemporaryDirectory()
        self.addCleanup(empty.cleanup)
        for event, groups in hooks.items():
            (group,) = groups
            (hook,) = group["hooks"]
            self.assertEqual(hook["type"], "command")
            self.assertLessEqual(hook["timeout"], 10)
            self.assertEqual(
                hook["command"],
                f"command -v by >/dev/null 2>&1 && by hook {events[event]} || true",
            )
            # Without by on PATH: silent, and exit 0.
            out = subprocess.run(
                ["/bin/sh", "-c", hook["command"]],
                input='{"session_id": "s", "cwd": "/"}',
                capture_output=True,
                text=True,
                env={"PATH": empty.name},
            )
            self.assertEqual((out.returncode, out.stdout, out.stderr), (0, "", ""))

    def test_the_manifest_names_no_hooks_file(self):
        # Claude Code finds hooks/hooks.json itself; the copy Branchyard
        # projects for its own turns has no hooks, so its manifest must not
        # name one (crates/branchyard/src/projection.rs).
        manifest = json.loads((package.PLUGIN / ".claude-plugin/plugin.json").read_text())
        self.assertNotIn("hooks", manifest)

    def test_every_command_has_a_description(self):
        commands = sorted((package.PLUGIN / "commands").glob("*.md"))
        self.assertEqual([c.name for c in commands], ["setup.md", "status.md", "wait.md"])
        for command in commands:
            text = command.read_text()
            self.assertTrue(text.startswith("---\ndescription: "), command.name)
            self.assertIn("\nargument-hint: ", text.split("\n---\n", 1)[0], command.name)


class InstallerTests(unittest.TestCase):
    """The installer, run on a plugin archive extracted outside the checkout."""

    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        plugin, _skill, _setup_skill, _sdk = package.build(self.root / "dist")
        with zipfile.ZipFile(plugin) as archive:
            archive.extractall(self.root / "extracted")
        self.plugin = self.root / "extracted/branchyard"
        self.installer = self.plugin / "scripts/install_skill.py"
        self.host = self.root / "host"

    def run_installer(self, *extra):
        return subprocess.run(
            [sys.executable, str(self.installer), "--destination", str(self.host), *extra],
            capture_output=True,
            text=True,
        )

    def test_preview_by_default_then_applies_then_refuses_a_different_install(self):
        preview = self.run_installer()
        self.assertEqual(preview.returncode, 0, preview.stderr)
        self.assertFalse(json.loads(preview.stdout)["applied"])
        self.assertFalse(self.host.exists())

        applied = self.run_installer("--apply")
        self.assertEqual(applied.returncode, 0, applied.stderr)
        installed = self.host / "delegate"
        self.assertEqual(
            (installed / "SKILL.md").read_bytes(),
            (package.SKILL / "SKILL.md").read_bytes(),
        )

        # An identical re-install is a no-op, not a refusal.
        again = self.run_installer("--apply")
        self.assertEqual(again.returncode, 0, again.stderr)
        self.assertTrue(json.loads(again.stdout)["unchanged"])

        # A changed destination is refused without --force ...
        (installed / "local-notes.md").write_text("do not delete me")
        refused = self.run_installer("--apply")
        self.assertEqual(refused.returncode, 2)
        self.assertEqual(json.loads(refused.stderr)["error"], "destination_exists")
        self.assertTrue((installed / "local-notes.md").exists())

        # ... and replaced with it.
        forced = self.run_installer("--apply", "--force")
        self.assertEqual(forced.returncode, 0, forced.stderr)
        self.assertTrue(json.loads(forced.stdout)["replaced"])
        self.assertFalse((installed / "local-notes.md").exists())
        self.assertEqual(
            (installed / "SKILL.md").read_bytes(),
            (package.SKILL / "SKILL.md").read_bytes(),
        )

    def test_installs_the_setup_skill_by_name(self):
        applied = self.run_installer("--skill", "setup", "--apply")
        self.assertEqual(applied.returncode, 0, applied.stderr)
        installed = self.host / "setup"
        for path, data in package.inputs(package.SETUP_SKILL).items():
            self.assertEqual((installed / path).read_bytes(), data)
        self.assertFalse((self.host / "delegate").exists())
        unknown = self.run_installer("--skill", "nope")
        self.assertEqual(unknown.returncode, 2)

    def test_refuses_a_non_directory_destination(self):
        self.host.mkdir(parents=True)
        (self.host / "delegate").write_text("not a skill")
        refused = self.run_installer("--apply")
        self.assertEqual(refused.returncode, 2)
        self.assertEqual(json.loads(refused.stderr)["error"], "destination_exists")

    def test_parallel_deck_installs_the_full_closure_and_runs_without_the_checkout(self):
        preview = self.run_installer("--skill", "parallel-deck")
        self.assertEqual(preview.returncode, 0, preview.stderr)
        self.assertEqual(json.loads(preview.stdout)["skills"], ["artifact-tools", "pptx", "parallel-deck"])
        self.assertFalse(self.host.exists())
        applied = self.run_installer("--skill", "parallel-deck", "--apply")
        self.assertEqual(applied.returncode, 0, applied.stderr)
        self.assertTrue(json.loads(applied.stdout)["applied"])
        for name in ("artifact-tools", "pptx", "parallel-deck"):
            for relative, content in package.inputs(self.plugin / "skills" / name).items():
                self.assertEqual((self.host / name / relative).read_bytes(), content)
        launcher = self.host / "artifact-tools/scripts/run.py"
        outside = self.root / "outside"
        outside.mkdir()
        launched = subprocess.run(
            [sys.executable, "-I", str(launcher), "--help"],
            cwd=outside,
            env={**os.environ, "HOME": str(self.root / "launcher-home")},
            capture_output=True,
            text=True,
        )
        self.assertEqual(launched.returncode, 0, launched.stderr)
        self.assertIn("pptx", launched.stdout)
        cache = self.host / "artifact-tools/scripts/__pycache__"
        cache.mkdir(exist_ok=True)
        (cache / "local.pyc").write_bytes(b"not a source file")
        again = self.run_installer("--skill", "parallel-deck", "--apply")
        self.assertEqual(again.returncode, 0, again.stderr)
        self.assertEqual(json.loads(again.stdout)["applied"], False)
        self.assertTrue(json.loads(again.stdout)["unchanged"])
        self.assertTrue((cache / "local.pyc").exists())

    def test_dependency_conflict_is_found_before_any_skill_is_written(self):
        modified = self.host / "pptx"
        modified.mkdir(parents=True)
        (modified / "SKILL.md").write_text("my existing skill")
        refused = self.run_installer("--skill", "parallel-deck", "--apply")
        self.assertEqual(refused.returncode, 2, refused.stderr)
        self.assertEqual(json.loads(refused.stderr)["error"], "destination_exists")
        self.assertEqual((modified / "SKILL.md").read_text(), "my existing skill")
        self.assertFalse((self.host / "artifact-tools").exists())
        self.assertFalse((self.host / "parallel-deck").exists())
        forced = self.run_installer("--skill", "parallel-deck", "--apply", "--force")
        self.assertEqual(forced.returncode, 0, forced.stderr)
        self.assertEqual(
            (modified / "SKILL.md").read_bytes(),
            (self.plugin / "skills/pptx/SKILL.md").read_bytes(),
        )
        actions = {entry["skill"]: entry["action"] for entry in json.loads(forced.stdout)["installations"]}
        self.assertEqual(actions, {"artifact-tools": "install", "pptx": "replace", "parallel-deck": "install"})

    def test_missing_dependency_payload_or_catalog_cycle_never_writes(self):
        skill = self.plugin / "skills/pptx/SKILL.md"
        original = skill.read_bytes()
        skill.unlink()
        refused = self.run_installer("--skill", "parallel-deck", "--apply")
        self.assertEqual(refused.returncode, 2, refused.stderr)
        self.assertEqual(json.loads(refused.stderr)["error"], "invalid_source")
        self.assertFalse(self.host.exists())
        skill.write_bytes(original)
        catalog = self.plugin / "capabilities.json"
        data = json.loads(catalog.read_text())
        next(entry for entry in data["skills"] if entry["id"] == "artifact-tools")["requires"] = ["parallel-deck"]
        catalog.write_text(json.dumps(data))
        cyclic = self.run_installer("--skill", "parallel-deck", "--apply")
        self.assertEqual(cyclic.returncode, 2, cyclic.stderr)
        self.assertIn("cyclic", json.loads(cyclic.stderr)["message"])
        self.assertFalse(self.host.exists())
        next(entry for entry in data["skills"] if entry["id"] == "pptx")["requires"] = ["missing-skill"]
        catalog.write_text(json.dumps(data))
        missing = self.run_installer("--skill", "parallel-deck", "--apply")
        self.assertEqual(missing.returncode, 2, missing.stderr)
        self.assertIn("unknown dependency", json.loads(missing.stderr)["message"])
        self.assertFalse(self.host.exists())

    def test_linked_dependencies_are_refused_even_with_force(self):
        outside = self.root / "outside"
        outside.mkdir()
        (outside / "SKILL.md").write_text("preserve outside")
        self.host.mkdir()
        (self.host / "pptx").symlink_to(outside, target_is_directory=True)
        refused = self.run_installer("--skill", "parallel-deck", "--apply", "--force")
        self.assertEqual(refused.returncode, 2, refused.stderr)
        self.assertEqual(json.loads(refused.stderr)["error"], "destination_exists")
        self.assertFalse((self.host / "artifact-tools").exists())
        self.assertEqual((outside / "SKILL.md").read_text(), "preserve outside")
        (self.host / "pptx").unlink()
        (self.plugin / "skills/pptx/linked.txt").symlink_to(outside / "SKILL.md")
        source_link = self.run_installer("--skill", "parallel-deck", "--apply")
        self.assertEqual(source_link.returncode, 2, source_link.stderr)
        self.assertEqual(json.loads(source_link.stderr)["error"], "invalid_source")
        self.assertFalse((self.host / "artifact-tools").exists())

    def test_byte_changes_are_detected_even_with_identical_size_and_mtime(self):
        self.assertEqual(self.run_installer("--apply").returncode, 0)
        path = self.host / "delegate/SKILL.md"
        original = path.read_bytes()
        metadata = path.stat()
        path.write_bytes(b"x" + original[1:])
        os.utime(path, ns=(metadata.st_atime_ns, metadata.st_mtime_ns))
        refused = self.run_installer("--apply")
        self.assertEqual(refused.returncode, 2, refused.stderr)
        self.assertEqual(path.read_bytes(), b"x" + original[1:])

    def test_executable_modes_are_preserved_and_source_bytecode_is_not_installed(self):
        source = self.plugin / "skills/delegate"
        executable = source / "run.sh"
        executable.write_text("#!/bin/sh\nexit 0\n")
        executable.chmod(0o755)
        (source / "__pycache__").mkdir()
        (source / "__pycache__/ignored.pyc").write_bytes(b"ignored")
        installed = self.run_installer("--apply")
        self.assertEqual(installed.returncode, 0, installed.stderr)
        self.assertEqual((self.host / "delegate/run.sh").stat().st_mode & 0o777, 0o755)
        self.assertFalse((self.host / "delegate/__pycache__").exists())
        self.assertEqual(self.run_installer("--apply").returncode, 0)

    def test_a_symlinked_host_parent_cannot_redirect_installation(self):
        actual = self.root / "actual"
        actual.mkdir()
        self.host.symlink_to(actual, target_is_directory=True)
        refused = self.run_installer("--skill", "parallel-deck", "--apply", "--force")
        self.assertEqual(refused.returncode, 2, refused.stderr)
        self.assertEqual(json.loads(refused.stderr)["error"], "destination_exists")
        self.assertEqual(list(actual.iterdir()), [])


class NativeSkillInstallTests(unittest.TestCase):
    """Native manifests deliver the complete skill tree into documented host paths."""

    def test_direct_native_destinations_keep_toolkit_and_dependency_payloads_together(self):
        expected = {
            "claude-code": "~/.claude/skills",
            "codex": "~/.agents/skills",
            "antigravity": "~/.gemini/antigravity-cli/skills",
        }
        catalog = json.loads((package.PLUGIN / "capabilities.json").read_text())
        names = {entry["id"] for entry in catalog["skills"]} | {"setup", "delegate"}
        for harness, destination in expected.items():
            with self.subTest(harness=harness):
                manifest = tomllib.loads((package.PLUGIN / "install" / f"{harness}.toml").read_text())
                self.assertIn("skills", manifest["provides"])
                installs = [entry for entry in manifest["file"] if entry["from"] == "skills"]
                self.assertEqual(installs, [{"from": "skills", "to": destination, "how": "write"}])
                for name in names:
                    self.assertTrue((package.PLUGIN / "skills" / name / "SKILL.md").is_file(), name)
                self.assertTrue((package.PLUGIN / "skills/artifact-tools/scripts/run.py").is_file())


class SdkArchiveRuntimeTests(unittest.TestCase):
    """The Python SDK archive, extracted outside the checkout and run
    against a stub `by`."""

    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        *_archives, sdk = package.build(self.root / "dist")
        with zipfile.ZipFile(sdk) as archive:
            archive.extractall(self.root / "extracted")
        self.module_path = self.root / "extracted/branchyard-sdk/branchyard.py"

    def _stub_by(self, reply: dict) -> Path:
        stub = self.root / "by"
        stub.write_text(f"#!/usr/bin/env python3\nimport json, sys\nprint(json.dumps({reply!r}))\n")
        stub.chmod(stub.stat().st_mode | stat.S_IEXEC)
        return stub

    def test_extracted_module_is_importable_and_matches_its_source(self):
        self.assertEqual(self.module_path.read_bytes(), (package.SDK / "branchyard.py").read_bytes())
        spec = importlib.util.spec_from_file_location("branchyard_extracted", self.module_path)
        module = importlib.util.module_from_spec(spec)
        # Its error classes are its sibling `branchyard_client`'s, which
        # it imports from beside it, as from the archive.
        sys.modules.pop("branchyard_client", None)
        sys.path.insert(0, str(self.module_path.parent))
        try:
            spec.loader.exec_module(module)
        finally:
            sys.path.remove(str(self.module_path.parent))
        self.assertEqual(
            Path(sys.modules.pop("branchyard_client").__file__).parent, self.module_path.parent, "the extracted sibling"
        )
        stub = self._stub_by(
            {
                "name": "demo",
                "status": {"state": "running"},
                "harness": "codex",
                "profile": "codex-app-server",
                "parent": None,
                "children": [],
                "depth": 0,
                "turns": 1,
                "candidate": None,
                "cost_usd": None,
                "subtree_cost_usd": 0.0,
                "max_usd": None,
                "remaining_usd": None,
                "envelope": None,
                "last_message": "",
            }
        )
        env = dict(os.environ)
        env["BRANCHYARD_BY"] = str(stub)
        code = (
            "import os, sys\n"
            f"sys.path.insert(0, {str(self.module_path.parent)!r})\n"
            "import branchyard\n"
            "result = branchyard.inspect()\n"
            "print(result.name, result.running)\n"
        )
        result = subprocess.run([sys.executable, "-c", code], env=env, capture_output=True, text=True)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout.strip(), "demo True")


class ReleaseVersionTests(unittest.TestCase):
    """`tools/release_version.py`: one version, everywhere it is written."""

    def run_tool(self, *args, root=ROOT):
        return subprocess.run(
            [sys.executable, str(ROOT / "tools/release_version.py"), "--root", str(root), *args],
            capture_output=True,
            text=True,
        )

    def test_every_field_carries_the_workspace_version(self):
        version = release_version.workspace_version()
        self.assertEqual(release_version.disagreements(), [])
        fields = release_version.fields()
        # Every kind of field is read: crate path dependencies, Cargo.lock, each manifest, the SDK.
        files = {relative for relative, _field, _value in fields}
        for needed in ["Cargo.lock", "crates/branchyard-cli/Cargo.toml", "sdk/python/pyproject.toml"]:
            self.assertIn(needed, files)
        self.assertLessEqual(
            set(release_version.JSON_FIELDS) | set(release_version.TOML_FIELDS) | set(release_version.TEXT_FIELDS),
            files,
        )
        workspace = tomllib.loads((ROOT / "Cargo.toml").read_text())["workspace"]["members"]
        locked = [field for relative, field, _value in fields if relative == "Cargo.lock"]
        self.assertEqual(len(locked), len(workspace))
        out = self.run_tool()
        self.assertEqual((out.returncode, out.stdout), (0, version + "\n"), out.stderr)
        out = self.run_tool("--pep440")
        self.assertEqual(out.stdout, release_version.pep440(version) + "\n")

    def test_python_spells_a_pre_release_the_pep_440_way(self):
        for version, python in [
            ("0.1.0", "0.1.0"),
            ("0.1.0-rc.1", "0.1.0rc1"),
            ("1.2.3-alpha.4", "1.2.3a4"),
            ("10.0.0-beta.12", "10.0.0b12"),
        ]:
            self.assertEqual(release_version.pep440(version), python)
        for unusable in ["0.1", "v0.1.0", "0.1.0-rc1", "0.1.0-dev.1", "0.1.0+build.5", "0.1.0-rc.1.2"]:
            with self.assertRaises(ValueError, msg=unusable):
                release_version.pep440(unusable)

    def test_a_tag_must_be_v_and_the_workspace_version(self):
        version = release_version.workspace_version()
        self.assertEqual(self.run_tool("--tag", f"v{version}").stdout, version + "\n")
        for wrong in [version, "v9.9.9", f"v{version}.1", f"release-{version}"]:
            out = self.run_tool("--tag", wrong)
            self.assertEqual(out.returncode, 1, wrong)
            self.assertIn("does not name the workspace version", out.stderr)
            self.assertEqual(out.stdout, "")

    def copy_tree(self, destination):
        """The files the tool reads or writes, copied out of the checkout."""
        names = {
            "Cargo.toml",
            "Cargo.lock",
            *release_version.JSON_FIELDS,
            *release_version.TOML_FIELDS,
            *release_version.TEXT_FIELDS,
        }
        names |= {path.relative_to(ROOT).as_posix() for path in release_version.members().values()}
        for name in names:
            (destination / name).parent.mkdir(parents=True, exist_ok=True)
            (destination / name).write_bytes((ROOT / name).read_bytes())
        return names

    def test_set_rewrites_every_field_and_nothing_else(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            names = self.copy_tree(root)
            old = release_version.workspace_version(root)
            out = self.run_tool("--set", "v2.0.0-beta.3", root=root)
            self.assertEqual((out.returncode, out.stdout), (0, "2.0.0-beta.3\n"), out.stderr)
            self.assertEqual(release_version.disagreements(root), [])
            self.assertEqual(release_version.workspace_version(root), "2.0.0-beta.3")
            self.assertIn('version = "2.0.0b3"', (root / "sdk/python/pyproject.toml").read_text())
            # Only version lines changed; every other byte of every file is as it was.
            for name in sorted(names):
                before = (ROOT / name).read_text().splitlines()
                after = (root / name).read_text().splitlines()
                self.assertEqual(len(before), len(after), name)
                for was, now in zip(before, after, strict=True):
                    if was != now:
                        self.assertTrue(old in was or release_version.pep440(old) in was, name)
                        python_version = release_version.TOML_FIELDS.get(name, (None, False))[1]
                        expected = (
                            was.replace(release_version.pep440(old), "2.0.0b3")
                            if python_version
                            else was.replace(old, "2.0.0-beta.3")
                        )
                        self.assertEqual(now, expected)
            # The registry crates in Cargo.lock keep their versions.
            lock = tomllib.loads((root / "Cargo.lock").read_text())["package"]
            registry = [p for p in lock if "source" in p]
            self.assertTrue(registry)
            original = {(p["name"], p["version"]) for p in tomllib.loads((ROOT / "Cargo.lock").read_text())["package"]}
            self.assertLessEqual({(p["name"], p["version"]) for p in registry}, original)
            # A field left behind is named, with the command that fixes it.
            herdr = root / "plugins/herdr/herdr-plugin.toml"
            herdr.write_text(herdr.read_text().replace('version = "2.0.0-beta.3"', 'version = "1.0.0"'))
            out = self.run_tool(root=root)
            self.assertEqual(out.returncode, 1)
            self.assertIn("plugins/herdr/herdr-plugin.toml version is '1.0.0', not '2.0.0-beta.3'", out.stderr)
            self.assertIn("next: python3 tools/release_version.py --set 2.0.0-beta.3", out.stderr)
            # A version neither Cargo nor Python can say is refused before anything is written.
            out = self.run_tool("--set", "2.0", root=root)
            self.assertEqual(out.returncode, 1)
            self.assertIn("is not a release version", out.stderr)
            self.assertEqual(release_version.workspace_version(root), "2.0.0-beta.3")

    def test_the_docs_name_the_workspace_version(self):
        version = release_version.workspace_version()
        python = release_version.pep440(version)
        patterns = [
            (r"\bv(\d+\.\d+\.\d+(?:-[a-z]+\.\d+)?)\b", version),  # a tag, or its download URL
            (r"--version (\d+\.\d+\.\d+\S*)", version),  # install.sh and the formula
            (r"\bby (\d+\.\d+\.\d+[A-Za-z0-9.+-]*)", version),  # what by --version prints
            (r"branchyard-(?:[a-z-]+-)?(\d+\.\d+\.\d+(?:-[a-z]+\.\d+)?)(?:-|\.zip)", version),  # archives
            (r"branchyard-(\d+\.\d+\.\d+(?:[a-z]+\d+)?)(?:-py3|\.tar\.gz)", python),  # the wheel and sdist
        ]
        for page in ["README.md", "docs/distribution.md", "docs/getting-started.md", "docs/upgrade.md", "docs/sdk.md"]:
            text = (ROOT / page).read_text()
            for pattern, wanted in patterns:
                for found in re.findall(pattern, text):
                    self.assertEqual(found, wanted, f"{page} names {found} ({pattern})")


class ReleaseWorkflowTests(unittest.TestCase):
    """Dist owns packaging; the generated workflow gates publication on native smoke."""

    def setUp(self):
        self.text = (ROOT / ".github/workflows/release.yml").read_text()
        self.config = tomllib.loads((ROOT / "dist-workspace.toml").read_text())

    def test_releases_are_tagged_and_smoke_tests_gate_publication(self):
        self.assertIn("  push:\n    branches: [main]\n    tags:\n      - 'v[0-9]+.[0-9]+.[0-9]+*'\n", self.text)
        self.assertIn("  pull_request:\n    paths:", self.text)
        self.assertIn("  workflow_dispatch:", self.text)
        self.assertIn("--draft --verify-tag", self.text)
        host = self.text.split("\n  host:\n", 1)[1].split("\n  custom-release-smoke:\n", 1)[0]
        self.assertIn("      - custom-release-smoke", host)
        self.assertIn("needs.custom-release-smoke.result == 'success'", host)
        self.assertIn("uses: ./.github/workflows/release-smoke.yml", self.text)
        self.assertIn("uses: ./.github/workflows/agy-image.yml", self.text)

    def test_pull_requests_plan_and_main_rehearses_the_release_inputs(self):
        # A pull request runs `dist plan` alone; a push to main that changes a release input builds
        # every target, the image and the smoke tests without publishing; a tag builds and drafts.
        self.assertEqual(self.config["dist"]["pr-run-mode"], "plan")
        spec = importlib.util.spec_from_file_location("release_triggers", ROOT / "tools/release_workflow.py")
        module = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(module)
        triggers = self.text.split("\non:\n", 1)[1].split("\njobs:\n", 1)[0]
        pull_request = triggers.split("  pull_request:\n    paths:\n", 1)[1].split("  push:\n", 1)[0]
        push = triggers.split("  push:\n", 1)[1].split("    paths:\n", 1)[1].split("\n\n", 1)[0] + "\n"
        for paths in (pull_request, push):
            self.assertEqual(re.findall(r"^      - (\S+)$", paths, re.M), list(module.RELEASE_INPUTS))
        for path in (
            "Cargo.lock",
            "dist-workspace.toml",
            "packaging/**",
            "install.sh",
            ".github/workflows/release*.yml",
        ):
            self.assertIn(path, module.RELEASE_INPUTS)
        builds = module.BUILDS
        self.assertTrue(builds.startswith("github.event_name != 'pull_request' || "), builds)
        for name in ("build-local-artifacts", "custom-agy-image"):
            job = re.split(r"\n  [\w-]+:\n", self.text.split(f"\n  {name}:\n", 1)[1], maxsplit=1)[0]
            condition = next(line for line in job.splitlines() if line.startswith("    if: "))
            self.assertIn(builds, condition, name)
            self.assertNotIn("publishing", condition, name)
        # The bootstrap and smoke jobs follow the builds, on a tag as on a rehearsal.
        for name in ("custom-release-extras", "custom-release-smoke"):
            job = re.split(r"\n  [\w-]+:\n", self.text.split(f"\n  {name}:\n", 1)[1], maxsplit=1)[0]
            self.assertNotIn("\n    if:", job, name)
        # Build caches are written by main alone: a tag reads them, and its own would serve no other run.
        setup = (ROOT / ".github/dist-build-setup.yml").read_text()
        self.assertIn("save-if: ${{ github.ref == 'refs/heads/main' }}", setup)

    def test_rehearsals_do_not_mutate_a_release_or_push_an_image(self):
        plan = self.text.split("\n  plan:\n", 1)[1].split("\n  build-local-artifacts:\n", 1)[0]
        self.assertNotIn("dist host", plan)
        self.assertIn("python3 tools/release_version.py", plan)
        self.assertIn("github.ref_type == 'tag' && (github.event_name == 'push' || inputs.draft == true)", plan)
        self.assertIn("if: needs.plan.outputs.publishing != 'true'", self.text)
        self.assertIn("name: release\n", self.text)
        image = (ROOT / ".github/workflows/agy-image.yml").read_text()
        self.assertIn("Publish immutable image metadata\n        if: inputs.publish", image)
        self.assertIn('"mode":"dry-run"', image)
        self.assertIn("if: needs.plan.outputs.publishing == 'true'", self.text)
        extras = (ROOT / ".github/workflows/release-extras.yml").read_text()
        self.assertIn("python3 tools/package.py --output artifacts", extras)
        self.assertIn("-m build sdk/python --outdir artifacts", extras)
        self.assertIn("if: inputs.publish", extras)
        self.assertIn("uses: actions/attest@1e69f48acb82d1966a394da916b4c1698aa569d6", extras)
        for subject in ("extras/SHA256SUMS", "extras/install.sh", "extras/*.whl", "extras/branchyard-*.tar.gz"):
            self.assertIn(subject, extras)

        homebrew = (ROOT / ".github/workflows/publish-homebrew.yml").read_text()
        self.assertIn("HOMEBREW_TAP_TOKEN", homebrew)
        self.assertIn("vamsiramakrishnan/homebrew-tap", homebrew)
        self.assertIn("Formula/branchyard.rb", homebrew)

        pypi = (ROOT / ".github/workflows/publish-pypi.yml").read_text()
        self.assertIn("vars.PUBLISH_PYPI == 'true'", pypi)
        self.assertIn("id-token: write", pypi)
        self.assertIn("pypa/gh-action-pypi-publish@", pypi)

        notes = (ROOT / "packaging/release-notes.md.in").read_text()
        self.assertIn("branchyard-cli-<target>.tar.gz", notes)
        self.assertIn("branchyard-cli-x86_64-unknown-linux-musl.tar.gz", notes)
        self.assertNotIn("branchyard-@VERSION@-<target>.tar.gz", notes)

    def test_actions_are_pinned_and_generated_configuration_is_reproducible(self):
        for path in [
            "cut-release.yml",
            "release.yml",
            "release-smoke.yml",
            "release-extras.yml",
            "publish-homebrew.yml",
            "publish-pypi.yml",
        ]:
            text = (ROOT / ".github/workflows" / path).read_text()
            for use in re.findall(r"uses:\s*(\S+)", text):
                use = use.strip("\"'")
                if not use.startswith("./"):
                    self.assertRegex(use, r"^[\w.-]+/[\w.-]+@[0-9a-f]{40}$")
        spec = importlib.util.spec_from_file_location("release_workflow", ROOT / "tools/release_workflow.py")
        module = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(module)
        self.assertEqual(module.require_smoke(self.text), self.text)
        self.assertEqual(module.rehearsals(self.text), self.text)
        self.assertEqual(module.python_runtime(self.text), self.text)
        self.assertEqual(module.retry_dropped_macs(self.text), self.text)
        self.assertEqual(module.retry_dropped_macs(self.text.replace("\n" + module.RETRY_JOB, "")), self.text)
        checked = subprocess.run(
            [sys.executable, str(ROOT / "tools/release_workflow.py"), "--check"], capture_output=True, text=True
        )
        self.assertEqual(checked.returncode, 0, checked.stderr)
        unguarded = self.text.replace(" && needs.custom-release-smoke.result == 'success'", "")
        self.assertEqual(module.require_smoke(unguarded), self.text)
        with self.assertRaises(ValueError):
            module.require_smoke("no generated host job")

    def test_python_is_selected_before_the_plan_reads_toml(self):
        python_setup = "actions/setup-python@a26af69be951a213d495a4c3e4e4022e16d87065"
        plan = self.text.split("\n  plan:\n", 1)[1].split("\n  build-local-artifacts:\n", 1)[0]
        self.assertLess(plan.index(python_setup), plan.index("python3 tools/release_version.py"))
        self.assertIn('python-version: "3.12"', plan)
        for job_name in ["build-global-artifacts", "host", "announce"]:
            job = re.split(r"\n  [\w-]+:\n", self.text.split(f"\n  {job_name}:\n", 1)[1], maxsplit=1)[0]
            self.assertIn(python_setup, job, job_name)
            self.assertIn('python-version: "3.12"', job, job_name)
        spec = importlib.util.spec_from_file_location("release_python", ROOT / "tools/release_workflow.py")
        module = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(module)
        downgraded = self.text.replace('python-version: "3.12"', 'python-version: "3.10"', 1)
        with self.assertRaisesRegex(ValueError, "require Python 3.12"):
            module.python_runtime(downgraded)

    def test_manual_cut_only_tags_the_tested_main_commit_and_dispatches_a_draft(self):
        workflow = (ROOT / ".github/workflows/cut-release.yml").read_text()
        header = workflow.split("\non:\n", 1)[1].split("\npermissions:", 1)[0]
        self.assertEqual(re.findall(r"^  (\w+):", header, re.M), ["workflow_dispatch"])
        self.assertIn("if: github.ref == 'refs/heads/main'", workflow)
        self.assertIn("permissions: {}", workflow)
        self.assertIn("      contents: write\n      actions: write", workflow)
        script = workflow.split("        run: |\n", 1)[1]
        self.assertNotIn("${{", script)
        self.assertIn('gh run list --workflow check.yml --branch main --event push --commit "$COMMIT"', script)
        self.assertIn('python3 tools/release_version.py --tag "$TAG"', script)
        self.assertNotIn("--force", script)

        # Exercise the workflow body with the real version checker and no remote writes.
        stubs = """
        git() {
          case "$1" in
            rev-parse) echo "$HEAD_SHA" ;;
            -c) echo "tag $*"; return "$TAG_STATUS" ;;
            push) echo "push $*"; return "$PUSH_STATUS" ;;
            *) return 1 ;;
          esac
        }
        gh() {
          case "$1" in
            run) echo "$CONCLUSION" ;;
            workflow) echo "dispatch $*" ;;
            *) return 1 ;;
          esac
        }
        """
        sha = "a" * 40
        tag = f"v{release_version.workspace_version()}"
        env = dict(
            os.environ,
            TAG=tag,
            COMMIT=sha,
            GITHUB_SHA=sha,
            HEAD_SHA=sha,
            CONCLUSION="success",
            TAG_STATUS="0",
            PUSH_STATUS="0",
        )
        for changes in [
            {"COMMIT": "b" * 40},
            {"HEAD_SHA": "c" * 40},
            {"GITHUB_SHA": "d" * 40},
            {"TAG": "v0.0.0-invalid"},
            {"CONCLUSION": ""},
            {"CONCLUSION": "failure"},
            {"TAG_STATUS": "1"},
            {"PUSH_STATUS": "1"},
            {},
        ]:
            with self.subTest(changes=changes):
                run = subprocess.run(
                    ["bash", "-c", stubs + script], cwd=ROOT, env={**env, **changes}, text=True, capture_output=True
                )
                if changes:
                    self.assertNotEqual(run.returncode, 0)
                    self.assertNotIn("dispatch ", run.stdout)
                    if "PUSH_STATUS" not in changes:
                        self.assertNotIn("push ", run.stdout)
                    if not changes.keys() & {"TAG_STATUS", "PUSH_STATUS"}:
                        self.assertNotIn("tag ", run.stdout)
                else:
                    self.assertEqual(run.returncode, 0, run.stderr)
                    self.assertIn(f"tag -a {tag} {sha} -m {tag}", run.stdout)
                    self.assertEqual(
                        run.stdout.splitlines()[-2:],
                        [
                            f"push push origin refs/tags/{tag}",
                            f"dispatch workflow run release.yml --ref {tag} -f draft=true",
                        ],
                    )

    def test_tag_releases_require_a_green_push_run_of_check_yml(self):
        plan = self.text.split("\n  plan:\n", 1)[1].split("\n  build-local-artifacts:\n", 1)[0]
        self.assertIn("    permissions:\n      contents: read\n      actions: read\n", plan)
        self.assertIn("      - name: Require green Verify foundation run on tagged commit\n", plan)
        self.assertIn(
            "        if: github.ref_type == 'tag' && (github.event_name == 'push' || inputs.draft == true)\n",
            plan,
        )
        self.assertIn('gh run list --repo "$GITHUB_REPOSITORY" --workflow check.yml', plan)
        self.assertIn('--commit "$GITHUB_SHA" --json conclusion,event', plan)
        spec = importlib.util.spec_from_file_location("release_check_gate", ROOT / "tools/release_workflow.py")
        assert spec is not None and spec.loader is not None
        module = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(module)
        self.assertEqual(module.require_green_check(self.text), self.text)

        without_step = self.text.replace(module.CHECK_GATE_STEP, "", 1)
        self.assertNotEqual(without_step, self.text)
        self.assertEqual(module.require_green_check(without_step), self.text)

        without_perm = self.text.replace("    permissions:\n      contents: read\n      actions: read\n", "", 1)
        self.assertNotEqual(without_perm, self.text)
        self.assertEqual(module.require_green_check(without_perm), self.text)

        # Execute the embedded bash/python check script against a fake `gh` binary.
        step = plan.split("      - name: Require green Verify foundation run on tagged commit\n", 1)[1]
        raw_script = step.split("        run: |\n", 1)[1].split("\n      - ", 1)[0]
        script = "\n".join(line[10:] if line.startswith("          ") else line for line in raw_script.splitlines())
        sha = "deadbeefcafebabe1234567890abcdef12345678"
        with tempfile.TemporaryDirectory() as tmp:
            bin_dir = Path(tmp) / "bin"
            bin_dir.mkdir()
            fake_gh = bin_dir / "gh"
            fake_gh.write_text('#!/bin/sh\nprintf "%s\\n" "$FAKE_GH_JSON"\n')
            fake_gh.chmod(0o755)
            base_env = {
                **os.environ,
                "PATH": f"{bin_dir}:{os.environ.get('PATH', '')}",
                "GITHUB_REPOSITORY": "owner/repo",
                "GITHUB_SHA": sha,
            }

            ok = subprocess.run(
                ["bash", "-c", script],
                env={**base_env, "FAKE_GH_JSON": json.dumps([{"event": "push", "conclusion": "success"}])},
                capture_output=True,
                text=True,
            )
            self.assertEqual(ok.returncode, 0, ok.stderr)

            for payload, expected in [
                ([{"event": "pull_request", "conclusion": "success"}], "pull_request"),
                ([{"event": "push", "conclusion": "failure"}], "no successful push run"),
                ([], "no successful push run"),
            ]:
                with self.subTest(payload=payload):
                    bad = subprocess.run(
                        ["bash", "-c", script],
                        env={**base_env, "FAKE_GH_JSON": json.dumps(payload)},
                        capture_output=True,
                        text=True,
                    )
                    self.assertNotEqual(bad.returncode, 0)
                    self.assertIn(sha, bad.stderr)
                    self.assertIn(expected, bad.stderr)

    def test_attestation_retry_is_bounded_and_keeps_the_second_failure_required(self):
        local = self.text.split("\n  build-local-artifacts:\n", 1)[1].split("\n  custom-agy-image:\n", 1)[0]
        first = local.split("      - name: Attest\n", 1)[1].split("      - name: Retry attestation\n", 1)[0]
        retry = local.split("      - name: Retry attestation\n", 1)[1].split("      - id: cargo-dist\n", 1)[0]
        self.assertIn("id: attest", first)
        self.assertIn("continue-on-error: true", first)
        self.assertIn("steps.attest.outcome == 'failure'", retry)
        self.assertNotIn("continue-on-error", retry)
        self.assertEqual(local.count("uses: actions/attest@"), 2)
        setup = (ROOT / ".github/dist-build-setup.yml").read_text()
        self.assertIn("Swatinem/rust-cache@", setup)
        self.assertIn("cache-on-failure: true", setup)

    def test_portable_and_native_artifacts_have_dist_owned_targets_and_resources(self):
        self.assertEqual(self.config["dist"]["cargo-dist-version"], "0.33.1")
        smoke = (ROOT / ".github/workflows/release-smoke.yml").read_text()
        entries = re.findall(r"- runner: (\S+)\n\s+target: (\S+)\n\s+runtime: (true|false)\n", smoke)
        runtime_targets = tomllib.loads((ROOT / "packaging/runtime/dist.toml").read_text())["dist"]["targets"]
        self.assertEqual(
            sorted((target, runtime) for _, target, runtime in entries),
            sorted(
                [(target, "false") for target in self.config["dist"]["targets"]]
                + [(t, "true") for t in runtime_targets]
            ),
            "every packaged target needs an installation smoke entry that executes it",
        )
        # x86_64-apple-darwin is cross-built on Apple silicon; its binary still runs on an Intel Mac.
        self.assertEqual(self.config["dist"]["github-custom-runners"]["x86_64-apple-darwin"], "macos-15")
        self.assertIn(("macos-15-intel", "x86_64-apple-darwin", "false"), entries)
        self.assertIn('--runtime "$RUNTIME" --target "$TARGET"', smoke)
        self.assertEqual(
            set(self.config["dist"]["targets"]),
            {
                "x86_64-unknown-linux-musl",
                "aarch64-unknown-linux-musl",
                "aarch64-apple-darwin",
                "x86_64-apple-darwin",
            },
        )
        runtime = tomllib.loads((ROOT / "packaging/runtime/dist.toml").read_text())
        self.assertEqual(set(runtime["package"]["binaries"]), {"by", "branchyard-server", "branchyard-bridge"})
        self.assertEqual(
            runtime["package"]["version"],
            tomllib.loads((ROOT / "Cargo.toml").read_text())["workspace"]["package"]["version"],
        )
        self.assertEqual(set(runtime["dist"]["targets"]), {"x86_64-unknown-linux-gnu", "aarch64-unknown-linux-gnu"})
        for source, packaged in [
            ("vendor/orca/LICENSE", "orca-LICENSE"),
            ("vendor/emdash/LICENSE.md", "emdash-LICENSE.md"),
        ]:
            self.assertEqual((ROOT / source).read_bytes(), (ROOT / "packaging/licenses" / packaged).read_bytes())
        import hashlib

        self.assertEqual(
            hashlib.sha256((ROOT / "packaging/licenses/msb-krun-vmm-LICENSE").read_bytes()).hexdigest(),
            "cfc7749b96f63bd31c3c42b5c471bf756814053e847c10f3eb003417bc523d30",
        )
        self.assertEqual(
            hashlib.sha256((ROOT / "packaging/licenses/msb-krun-vmm-THIRD-PARTY").read_bytes()).hexdigest(),
            "27d2a3f846e1ca85546c85117757b8a2d3f951b28cc69554e2d5ae3d9a32635c",
        )
        image = (ROOT / "deploy/Dockerfile.agy").read_text()
        self.assertIn("COPY LICENSE THIRD_PARTY.md /usr/share/doc/branchyard/", image)
        self.assertIn("COPY packaging/licenses /usr/share/doc/branchyard/licenses/", image)
        cli = tomllib.loads((ROOT / "crates/branchyard-cli/Cargo.toml").read_text())["package"]["metadata"]["dist"]
        for name in [
            "cloud_setup.py",
            "compute_gce.py",
            "substrate_gke.py",
            "Dockerfile.substrate",
            "substrate-entrypoint.sh",
        ]:
            self.assertTrue(any(path.endswith("/" + name) for path in cli["include"]), name)


def _fake_release(directory, version, target, by_text="#!/bin/sh\necho 'by 9.9.9'\n"):
    """Create dist-shaped archives and checksum-checking generated installer fixtures."""
    import hashlib

    release = directory / "release"
    release.mkdir(exist_ok=True)
    packages = {
        "branchyard-cli": {"by": by_text},
        "branchyard-server": {"branchyard-server": "#!/bin/sh\nexit 0\n"},
        "branchyard-bridge": {"branchyard-bridge": "#!/bin/sh\nexit 0\n"},
        "branchyard-runtime": {
            "by": by_text,
            "branchyard-server": "#!/bin/sh\nexit 0\n",
            "branchyard-bridge": "#!/bin/sh\nexit 0\n",
        },
    }
    for package_name, binaries in packages.items():
        name = f"{package_name}-{target}"
        stage = directory / "stage" / name
        stage.mkdir(parents=True, exist_ok=True)
        for binary, text in binaries.items():
            (stage / binary).write_text(text)
            (stage / binary).chmod(0o755)
        archive = release / f"{name}.tar.gz"
        subprocess.run(["tar", "-C", str(stage.parent), "-czf", str(archive), name], check=True)
        digest = hashlib.sha256(archive.read_bytes()).hexdigest()
        installer = release / f"{package_name}-installer.sh"
        installer.write_text(
            "#!/bin/sh\nset -eu\n"
            f'APP_VERSION="{version}"\n'
            "work=$(mktemp -d)\ntrap 'rm -rf \"$work\"' EXIT\n"
            'case "$INSTALLER_DOWNLOAD_URL" in\n'
            f'file://*) cp "${{INSTALLER_DOWNLOAD_URL#file://}}/{archive.name}" "$work/archive" ;;\n'
            f'*) curl -fsSL "$INSTALLER_DOWNLOAD_URL/{archive.name}" -o "$work/archive" ;;\n'
            "esac\n"
            "actual=$(sha256sum \"$work/archive\" | awk '{print $1}')\n"
            f'[ "$actual" = "{digest}" ] || {{ echo "checksum mismatch" >&2; exit 1; }}\n'
            'tar -xzf "$work/archive" -C "$work"\n'
            'mkdir -p "$CARGO_DIST_FORCE_INSTALL_DIR"\n'
            + "".join(f'cp "$work/{name}/{binary}" "$CARGO_DIST_FORCE_INSTALL_DIR/{binary}"\n' for binary in binaries)
        )
    return release


class InstallScriptTests(unittest.TestCase):
    """The bootstrap delegates to dist installers, including mirrors and terminal handoff."""

    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.target = "x86_64-unknown-linux-musl"
        self.release = _fake_release(self.root, "1.2.3", self.target)
        self.prefix = self.root / "prefix with spaces"

    def run_install(self, *args):
        return subprocess.run(
            ["sh", str(ROOT / "install.sh"), *args],
            capture_output=True,
            text=True,
            env={"PATH": os.environ["PATH"], "HOME": str(self.root)},
            timeout=30,
        )

    def test_it_is_posix_sh(self):
        self.assertEqual(subprocess.run(["sh", "-n", str(ROOT / "install.sh")]).returncode, 0)
        self.assertNotIn("sudo ", (ROOT / "install.sh").read_text())
        self.assertNotIn("[[", (ROOT / "install.sh").read_text())

    def test_installs_three_binaries_and_reinstall_replaces(self):
        args = ["--version", "v1.2.3", "--prefix", str(self.prefix), "--base-url", self.release.as_uri(), "--no-setup"]
        out = self.run_install(*args)
        self.assertEqual(out.returncode, 0, out.stderr)
        self.assertIn("Installed by 9.9.9", out.stdout)
        for binary in ("by", "branchyard-server", "branchyard-bridge"):
            self.assertEqual(stat.S_IMODE((self.prefix / "bin" / binary).stat().st_mode), 0o755)
        self.assertEqual(self.run_install(*args).returncode, 0)
        relative = os.path.relpath(self.release, ROOT)
        mirrored = self.run_install(
            "--version", "1.2.3", "--prefix", str(self.prefix), "--base-url", relative, "--no-setup"
        )
        self.assertEqual(mirrored.returncode, 0, mirrored.stderr)

    def test_a_tampered_archive_installs_nothing(self):
        archive = self.release / f"branchyard-cli-{self.target}.tar.gz"
        with archive.open("ab") as stream:
            stream.write(b"tampered")
        out = self.run_install("--version", "1.2.3", "--prefix", str(self.prefix), "--base-url", self.release.as_uri())
        self.assertNotEqual(out.returncode, 0)
        self.assertIn("checksum mismatch", out.stderr)
        self.assertFalse((self.prefix / "bin/by").exists())

    def test_an_installed_binary_that_cannot_start_is_reported(self):
        _fake_release(self.root, "1.2.3", self.target, "#!/bin/sh\nexit 13\n")
        out = self.run_install("--prefix", str(self.prefix), "--base-url", self.release.as_uri(), "--no-setup")
        self.assertNotEqual(out.returncode, 0)
        self.assertIn("installed by could not execute", out.stderr)

    def test_latest_uses_installer_version_and_pins_remaining_downloads(self):
        fake_bin = self.root / "bin"
        fake_bin.mkdir()
        curl = fake_bin / "curl"
        curl.write_text(
            "#!/bin/sh\nset -eu\nurl=\nout=\n"
            'while [ "$#" -gt 0 ]; do\n'
            'case "$1" in -o) out=$2; shift 2 ;; https://*) url=$1; shift ;; *) shift ;; esac\ndone\n'
            'printf "%s\\n" "$url" >> "$HOME/downloads"\n'
            f'cp "{self.release}/' + '${url##*/}" "$out"\n'
        )
        curl.chmod(0o755)
        out = subprocess.run(
            ["sh", str(ROOT / "install.sh"), "--prefix", str(self.prefix), "--no-setup"],
            capture_output=True,
            text=True,
            timeout=30,
            env={"PATH": f"{fake_bin}:{os.environ['PATH']}", "HOME": str(self.root)},
        )
        self.assertEqual(out.returncode, 0, out.stderr)
        downloads = (self.root / "downloads").read_text().splitlines()
        self.assertIn("/releases/latest/download/branchyard-cli-installer.sh", downloads[0])
        self.assertTrue(all("/download/v1.2.3/" in url for url in downloads[1:]), downloads)
        self.assertNotIn("different release", out.stderr)

    def test_explicit_headless_setup_and_runtime_flavor(self):
        by = (
            '#!/bin/sh\nif [ "$1" = --version ]; then echo "by 9.9.9"; '
            'else printf "%s\\n" "$*" > "$HOME/setup-arguments"; fi\n'
        )
        _fake_release(self.root, "1.2.3", self.target, by)
        out = self.run_install(
            "--prefix", str(self.prefix), "--base-url", str(self.release), "--setup", "--yes", "--runtime"
        )
        self.assertEqual(out.returncode, 0, out.stderr)
        self.assertEqual((self.root / "setup-arguments").read_text().strip(), "setup --yes --up")

    def test_setup_failure_is_returned_and_no_terminal_has_a_remedy(self):
        by = '#!/bin/sh\nif [ "$1" = --version ]; then echo "by 9.9.9"; else exit 17; fi\n'
        _fake_release(self.root, "1.2.3", self.target, by)
        out = self.run_install("--prefix", str(self.prefix), "--base-url", self.release.as_uri(), "--setup", "--yes")
        self.assertEqual(out.returncode, 17)
        out = self.run_install("--prefix", str(self.prefix), "--base-url", self.release.as_uri(), "--setup")
        self.assertNotEqual(out.returncode, 0)
        self.assertIn("guided setup needs a terminal", out.stderr)
        self.assertIn("installed successfully", out.stderr)

    @unittest.skipUnless(
        sys.platform.startswith("linux") and shutil.which("script"),
        "util-linux script provides the controlling terminal",
    )
    def test_piped_installer_hands_setup_a_real_terminal(self):
        by = (
            '#!/bin/sh\nif [ "$1" = --version ]; then echo "by 9.9.9"; exit 0; fi\n'
            '[ -t 0 ] || exit 41\nprintf "Continue? "\n'
            'IFS= read -r answer\n[ "$answer" = ready ] || exit 42\n'
            'printf "%s\\n" "$*" > "$HOME/setup-arguments"\n'
        )
        _fake_release(self.root, "1.2.3", self.target, by)
        command = (
            shlex.join(["cat", str(ROOT / "install.sh")])
            + " | "
            + shlex.join(
                [
                    "sh",
                    "-s",
                    "--",
                    "--setup",
                    "--prefix",
                    str(self.prefix),
                    "--base-url",
                    self.release.as_uri(),
                ]
            )
        )
        result = subprocess.run(
            ["script", "-qec", command, "/dev/null"],
            input="ready\n",
            capture_output=True,
            text=True,
            env={"PATH": os.environ["PATH"], "HOME": str(self.root)},
            timeout=30,
        )
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("Continue?", result.stdout)
        self.assertEqual((self.root / "setup-arguments").read_text().strip(), "setup --guided")

    def test_it_refuses_invalid_sources_versions_and_dry_run_writes_nothing(self):
        for args, message in [
            (["--base-url", "http://example.invalid/r"], "refusing plain http"),
            (["--version", "bad/version"], "version must"),
            (["--prefix", "relative"], "absolute path"),
            (["--base-url", self.release.as_uri(), "--version", "2.0.0"], "requested 2.0.0"),
        ]:
            self.assertIn(message, self.run_install(*args).stderr)
        out = self.run_install("--dry-run", "--prefix", str(self.prefix))
        self.assertEqual(out.returncode, 0, out.stderr)
        self.assertIn("latest/download", out.stdout)
        self.assertIn("target:", out.stdout)
        self.assertIn("mode: portable", out.stdout)
        self.assertIn(f"prefix: {self.prefix}", out.stdout)
        self.assertFalse(self.prefix.exists())
        out = self.run_install("--version", "1.2.3", "--dry-run")
        self.assertIn("/download/v1.2.3", out.stdout)

    def test_base_url_trailing_slash_is_stripped_for_latest_pinning(self):
        fake_bin = self.root / "bin-slash"
        fake_bin.mkdir()
        curl = fake_bin / "curl"
        curl.write_text(
            "#!/bin/sh\nset -eu\nurl=\nout=\n"
            'while [ "$#" -gt 0 ]; do\n'
            'case "$1" in -o) out=$2; shift 2 ;; https://*) url=$1; shift ;; *) shift ;; esac\ndone\n'
            'printf "%s\\n" "$url" >> "$HOME/downloads-slash"\n'
            f'cp "{self.release}/' + '${url##*/}" "$out"\n'
        )
        curl.chmod(0o755)
        out = subprocess.run(
            [
                "sh",
                str(ROOT / "install.sh"),
                "--base-url",
                "https://github.com/vamsiramakrishnan/branchyard/releases/latest/download///",
                "--prefix",
                str(self.prefix),
                "--no-setup",
                "--no-modify-path",
            ],
            capture_output=True,
            text=True,
            timeout=30,
            env={"PATH": f"{fake_bin}:{os.environ['PATH']}", "HOME": str(self.root)},
        )
        self.assertEqual(out.returncode, 0, out.stderr)
        downloads = (self.root / "downloads-slash").read_text().splitlines()
        self.assertIn("/releases/latest/download/branchyard-cli-installer.sh", downloads[0])
        self.assertTrue(all("/download/v1.2.3/" in url for url in downloads[1:]), downloads)

    def test_runtime_preflight_refuses_non_linux_and_unsupported_arch(self):
        for fake_os, fake_arch in [("Darwin", "arm64"), ("Linux", "armv7l")]:
            with self.subTest(os=fake_os, arch=fake_arch):
                fake_bin = self.root / f"uname-{fake_os}-{fake_arch}"
                fake_bin.mkdir()
                uname = fake_bin / "uname"
                uname.write_text(
                    "#!/bin/sh\n"
                    f'if [ "${{1:-}}" = "-s" ]; then echo "{fake_os}"; '
                    f'elif [ "${{1:-}}" = "-m" ]; then echo "{fake_arch}"; '
                    f'else echo "{fake_os}"; fi\n'
                )
                uname.chmod(0o755)
                out = subprocess.run(
                    [
                        "sh",
                        str(ROOT / "install.sh"),
                        "--runtime",
                        "--base-url",
                        self.release.as_uri(),
                        "--prefix",
                        str(self.prefix),
                        "--no-setup",
                    ],
                    capture_output=True,
                    text=True,
                    timeout=30,
                    env={"PATH": f"{fake_bin}:{os.environ['PATH']}", "HOME": str(self.root)},
                )
                self.assertNotEqual(out.returncode, 0)
                self.assertIn("--runtime requires Linux", out.stderr)
                self.assertFalse((self.prefix / "bin/by").exists())

    def test_installer_scripts_are_verified_against_sha256sums_when_present(self):
        import hashlib

        sums = self.release / "SHA256SUMS"
        records = []
        for path in sorted(self.release.iterdir()):
            if path.is_file():
                records.append(f"{hashlib.sha256(path.read_bytes()).hexdigest()}  {path.name}\n")
        sums.write_text("".join(records))

        ok = self.run_install(
            "--prefix", str(self.prefix), "--base-url", self.release.as_uri(), "--no-setup", "--no-modify-path"
        )
        self.assertEqual(ok.returncode, 0, ok.stderr)

        # Real releases built in parallel with cargo-dist global artifacts may list only
        # archives and bootstrap extras in SHA256SUMS without *-installer.sh entries.
        archive_only = [line for line in records if "-installer.sh" not in line]
        sums.write_text("".join(archive_only))
        ok_archives = self.run_install(
            "--prefix", str(self.prefix), "--base-url", self.release.as_uri(), "--no-setup", "--no-modify-path"
        )
        self.assertEqual(ok_archives.returncode, 0, ok_archives.stderr)

        # Tampering with a listed installer script fails closed and leaves existing install untouched.
        sums.write_text("".join(records))
        fresh_prefix = self.root / "tampered-installer-prefix"
        installer = self.release / "branchyard-server-installer.sh"
        installer.write_text(installer.read_text() + "# tampered\n")
        bad = self.run_install(
            "--prefix", str(fresh_prefix), "--base-url", self.release.as_uri(), "--no-setup", "--no-modify-path"
        )
        self.assertNotEqual(bad.returncode, 0)
        self.assertIn("checksum mismatch for branchyard-server-installer.sh", bad.stderr)
        self.assertFalse((fresh_prefix / "bin/by").exists())

    def test_atomic_staging_leaves_prefix_untouched_when_binary_fails_version_check(self):
        # Install a working set first.
        ok = self.run_install(
            "--prefix", str(self.prefix), "--base-url", self.release.as_uri(), "--no-setup", "--no-modify-path"
        )
        self.assertEqual(ok.returncode, 0, ok.stderr)
        original_by = (self.prefix / "bin/by").read_bytes()

        # Now point at a release where branchyard-bridge fails `--version`.
        broken_root = self.root / "broken-stage"
        broken_root.mkdir()
        broken_release = _fake_release(broken_root, "2.0.0", self.target, "#!/bin/sh\necho 'by 2.0.0'\n")
        # Replace branchyard-bridge archive with a failing binary and recompute its installer checksum.
        import hashlib

        stage = broken_root / "bad-bridge" / f"branchyard-bridge-{self.target}"
        stage.mkdir(parents=True)
        (stage / "branchyard-bridge").write_text("#!/bin/sh\nexit 9\n")
        (stage / "branchyard-bridge").chmod(0o755)
        archive = broken_release / f"branchyard-bridge-{self.target}.tar.gz"
        subprocess.run(["tar", "-C", str(stage.parent), "-czf", str(archive), stage.name], check=True)
        digest = hashlib.sha256(archive.read_bytes()).hexdigest()
        installer = broken_release / "branchyard-bridge-installer.sh"
        installer.write_text(re.sub(r"[0-9a-f]{64}", digest, installer.read_text()))

        failed = self.run_install(
            "--prefix", str(self.prefix), "--base-url", broken_release.as_uri(), "--no-setup", "--no-modify-path"
        )
        self.assertNotEqual(failed.returncode, 0)
        self.assertIn("installed branchyard-bridge could not execute", failed.stderr)
        self.assertEqual((self.prefix / "bin/by").read_bytes(), original_by)

    def test_no_modify_path_completions_uninstall_and_verify_attestation(self):
        import hashlib

        by_stub = (
            "#!/bin/sh\n"
            'case "${1:-}" in\n'
            '  --version) echo "by 1.2.3" ;;\n'
            '  man) echo ".TH BY 1" ;;\n'
            '  completions) echo "# completions for ${2:-}" ;;\n'
            "  *) exit 0 ;;\n"
            "esac\n"
        )
        _fake_release(self.root, "1.2.3", self.target, by_stub)
        sums = self.release / "SHA256SUMS"
        records = [
            f"{hashlib.sha256(p.read_bytes()).hexdigest()}  {p.name}\n"
            for p in sorted(self.release.iterdir())
            if p.is_file()
        ]
        sums.write_text("".join(records))

        fake_bin = self.root / "fake-gh"
        fake_bin.mkdir()
        gh = fake_bin / "gh"
        gh.write_text('#!/bin/sh\nprintf "%s\\n" "$*" > "$HOME/gh-args"\nexit 0\n')
        gh.chmod(0o755)

        out = subprocess.run(
            [
                "sh",
                str(ROOT / "install.sh"),
                "--prefix",
                str(self.prefix),
                "--base-url",
                self.release.as_uri(),
                "--no-setup",
                "--no-modify-path",
                "--verify-attestation",
                "--completions",
            ],
            capture_output=True,
            text=True,
            timeout=30,
            env={
                "PATH": f"{fake_bin}:{os.environ['PATH']}",
                "HOME": str(self.root),
                "SHELL": "/bin/bash",
            },
        )
        self.assertEqual(out.returncode, 0, out.stderr)
        self.assertFalse((self.root / ".profile").exists())
        self.assertIn(f'export PATH="{self.prefix}/bin:$PATH"', out.stdout)
        self.assertIn("--repo vamsiramakrishnan/branchyard", (self.root / "gh-args").read_text())
        self.assertTrue((self.prefix / "share/man/man1/by.1").is_file())
        self.assertTrue((self.prefix / "share/bash-completion/completions/by").is_file())

        # Uninstall dry-run reports files without deleting them; real uninstall deletes them.
        dry = self.run_install("--uninstall", "--dry-run", "--prefix", str(self.prefix))
        self.assertEqual(dry.returncode, 0, dry.stderr)
        self.assertIn("would remove", dry.stdout)
        self.assertTrue((self.prefix / "bin/by").exists())

        removed = self.run_install("--uninstall", "--prefix", str(self.prefix))
        self.assertEqual(removed.returncode, 0, removed.stderr)
        for rel in (
            "bin/by",
            "bin/branchyard-server",
            "bin/branchyard-bridge",
            "share/man/man1/by.1",
            "share/bash-completion/completions/by",
        ):
            self.assertFalse((self.prefix / rel).exists(), rel)

    def test_dry_run_homebrew_shadow_and_macos_quarantine_hint(self):
        brew_root = self.root / "fake-homebrew"
        (brew_root / "bin").mkdir(parents=True)
        (brew_root / "bin/by").write_text("#!/bin/sh\necho 'by 0.1.0'\n")
        (brew_root / "bin/by").chmod(0o755)
        (brew_root / "bin/brew").write_text(f'#!/bin/sh\necho "{brew_root}"\n')
        (brew_root / "bin/brew").chmod(0o755)

        dry = subprocess.run(
            ["sh", str(ROOT / "install.sh"), "--dry-run", "--prefix", str(self.prefix)],
            capture_output=True,
            text=True,
            timeout=30,
            env={"PATH": f"{brew_root / 'bin'}:{os.environ['PATH']}", "HOME": str(self.root)},
        )
        self.assertEqual(dry.returncode, 0, dry.stderr)
        self.assertIn("Homebrew by", dry.stdout)
        self.assertIn("may shadow", dry.stdout)

        # Simulated macOS host with quarantine xattr present.
        mac_bin = self.root / "fake-mac"
        mac_bin.mkdir()
        (mac_bin / "uname").write_text(
            "#!/bin/sh\n"
            'if [ "${1:-}" = "-s" ]; then echo Darwin; '
            'elif [ "${1:-}" = "-m" ]; then echo arm64; '
            "else echo Darwin; fi\n"
        )
        (mac_bin / "uname").chmod(0o755)
        (mac_bin / "xattr").write_text("#!/bin/sh\necho 0081;exit 0\n")
        (mac_bin / "xattr").chmod(0o755)
        out = subprocess.run(
            [
                "sh",
                str(ROOT / "install.sh"),
                "--prefix",
                str(self.prefix),
                "--base-url",
                self.release.as_uri(),
                "--no-setup",
                "--no-modify-path",
            ],
            capture_output=True,
            text=True,
            timeout=30,
            env={"PATH": f"{mac_bin}:{os.environ['PATH']}", "HOME": str(self.root)},
        )
        self.assertEqual(out.returncode, 0, out.stderr)
        self.assertIn("xattr -d com.apple.quarantine", out.stdout)


class ReleaseAssetTests(unittest.TestCase):
    def test_assets_hash_shipped_files_after_granular_dist_manifests_are_removed(self):
        import hashlib

        spec = importlib.util.spec_from_file_location("release_assets", ROOT / "tools/release_assets.py")
        module = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(module)
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            for target in [
                "aarch64-apple-darwin",
                "x86_64-apple-darwin",
                "aarch64-unknown-linux-musl",
                "x86_64-unknown-linux-musl",
            ]:
                release = _fake_release(root, "0.0.1", target)
            for name in [
                "dist-manifest.json",
                "microsandbox-runtime.json",
                "microsandbox-runtime-x86_64-unknown-linux-gnu.tar.provenance.json",
                "runtime-images.json",
            ]:
                (release / name).write_text(json.dumps({"asset": name}))
            reports = ["plan-dist-manifest.json", "global-dist-manifest.json", f"{target}-dist-manifest.json"]
            for name in reports:
                (release / name).write_text(json.dumps({"report": name}))
            bootstrap, sums, formula = module.build_assets(release, root / "output")
            self.assertEqual(bootstrap.read_bytes(), (ROOT / "install.sh").read_bytes())
            self.assertIn(hashlib.sha256(bootstrap.read_bytes()).hexdigest() + "  install.sh", sums.read_text())
            self.assertIn("resource binary", formula.read_text())
            # The host and rehearsal remove these reports before uploading assets.
            for name in reports:
                (release / name).unlink()
            shutil.copyfile(bootstrap, release / bootstrap.name)
            recorded = {name: digest for digest, name in (line.split() for line in sums.read_text().splitlines())}
            self.assertEqual(
                recorded,
                {path.name: hashlib.sha256(path.read_bytes()).hexdigest() for path in release.iterdir()},
            )
        for tool in ["release_assets.py", "release_smoke.py"]:
            result = subprocess.run(
                [sys.executable, str(ROOT / "tools" / tool), "--help"], capture_output=True, text=True
            )
            self.assertEqual(result.returncode, 0, result.stderr)


class HomebrewFormulaTests(unittest.TestCase):
    def setUp(self):
        spec = importlib.util.spec_from_file_location("homebrew_formula", ROOT / "tools/homebrew_formula.py")
        self.module = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(self.module)

    def test_the_template_fills_from_sha256sums(self):
        sums = "".join(
            f"{str(i) * 64}  {package}-{target}.tar.gz\n"
            for i, target in enumerate(self.module.TARGETS)
            for package in self.module.PACKAGES
        )
        formula = self.module.render("1.2.3", sums)
        self.assertNotRegex(formula, r"@[A-Z0-9_]+@")
        self.assertIn('version "1.2.3"', formula)
        self.assertIn("releases/download/v1.2.3", formula)
        self.assertIn('"branchyard-cli" => "' + "0" * 64 + '"', formula)
        self.assertIn("strategy :github_latest", formula)
        self.assertIn("#{bin}/by --version", formula)
        self.assertIn("#{bin}/branchyard-server --version", formula)
        self.assertIn("#{bin}/branchyard-bridge --version", formula)
        self.assertIn("def caveats", formula)
        self.assertIn("by setup --guided", formula)
        with self.assertRaisesRegex(ValueError, "lists no"):
            self.module.render("1.2.3", sums.splitlines()[0])


class HarnessImageTests(unittest.TestCase):
    """`deploy/Dockerfile.harnesses`, statically: no container runtime here."""

    def setUp(self):
        self.text = (ROOT / "deploy/Dockerfile.harnesses").read_text()

    def test_the_build_stage_is_deploy_dockerfiles(self):
        def stage(text):
            start = text.index("FROM rust:")
            return text[start : text.index("\nFROM ", start + 1)]

        self.assertEqual(stage(self.text), stage((ROOT / "deploy/Dockerfile").read_text()))

    def test_runtime_images_are_pinned_by_digest_and_run_as_a_user(self):
        froms = re.findall(r"^FROM (\S+)", self.text, re.M)
        self.assertEqual(len(froms), 3)
        for image in froms[1:]:
            self.assertRegex(image, r"^node:22[\w.-]*@sha256:[0-9a-f]{64}$")
        self.assertRegex(self.text, r"\nUSER branchyard\n")
        self.assertIn("openssh-client", self.text)
        self.assertIn(" git ", self.text)
        self.assertIn("npm ci --omit=dev", self.text)
        self.assertNotIn("npm install", self.text)
        self.assertNotRegex(self.text, r"(?i)ENV [^\n]*(KEY|TOKEN|SECRET)")

    def test_harnesses_are_the_qualified_pins_with_integrity(self):
        manifest = json.loads((ROOT / "deploy/harnesses/package.json").read_text())
        lock = json.loads((ROOT / "deploy/harnesses/package-lock.json").read_text())
        qualify = (ROOT / ".github/workflows/qualify.yml").read_text()
        for package, version in manifest["dependencies"].items():
            self.assertRegex(version, r"^\d+\.\d+\.\d+$", "exact pins only")
            self.assertIn(f"{package}@{version}", qualify)
            self.assertEqual(lock["packages"][f"node_modules/{package}"]["version"], version)
        self.assertEqual(lock["packages"][""]["dependencies"], manifest["dependencies"])
        for path, entry in lock["packages"].items():
            if not path:
                continue
            self.assertRegex(entry.get("integrity", ""), r"^sha512-", path)
            self.assertTrue(entry["resolved"].startswith("https://registry.npmjs.org/"), path)


if __name__ == "__main__":
    unittest.main()
