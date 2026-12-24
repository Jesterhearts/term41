"""Exercise installer rollback with the macOS tools stubbed out."""

import os
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path

INSTALLER = Path(__file__).with_name("install_macos.sh")
REGISTER = (
    "/System/Library/Frameworks/CoreServices.framework/Frameworks/"
    "LaunchServices.framework/Support/lsregister"
)

TOOLS = """#!/bin/sh
set -eu
case "${0##*/}" in
    uname) echo Darwin ;;
    xcrun|sips|iconutil) : ;;
    codesign)
        if [ "$1" = --verify ]; then
            case "$FAULT" in
                verify) exit 1 ;;
                unmanaged)
                    app="$HOME/Applications/term41.app"
                    mkdir -p "$app/Contents/MacOS"
                    echo unmanaged > "$app/Contents/MacOS/term41"
                    ;;
                concurrent)
                    for argument in "$INSTALL_BINARY" --uninstall; do
                        if sh "$INSTALL_SCRIPT" "$argument" 2>"$LOCK_ERROR"; then exit 1; fi
                        grep -q 'Could not acquire the term41 installer lock' "$LOCK_ERROR"
                    done
                    ;;
            esac
        fi
        ;;
    mv)
        case "$1:$2" in
            */Applications/term41.app:*/previous.app) step=backup ;;
            */.term41.*/term41.app:*/Applications/term41.app) step=publish ;;
            */previous.app:*/Applications/term41.app) step=restore ;;
            *) step=rollback ;;
        esac
        [ "$FAULT" != "$step" ] || exit 1
        if [ "$FAULT" = restore ] && [ "$step" = publish ]; then exit 1; fi
        "$REAL_MV" "$@"
        if [ "$FAULT" = "$step-term" ]; then kill -TERM "$PPID"; fi
        ;;
    lsregister)
        version=$(cat "$2/Contents/MacOS/term41")
        printf '%s\\n' "$version" >> "$REGISTER_LOG"
        if [ "$version" = new ]; then
            case "$FAULT" in
                register|rollback) exit 1 ;;
                register-term) kill -TERM "$PPID" ;;
            esac
        fi
        ;;
esac
"""


@unittest.skipUnless(os.name == "posix", "requires a POSIX shell")
class MacOSInstallTests(unittest.TestCase):
    def install(self, fault="", installed=True, *, uninstall=False):
        scratch = tempfile.TemporaryDirectory()
        self.addCleanup(scratch.cleanup)
        root = Path(scratch.name)
        home = root / "home"
        apps = home / "Applications"
        app = apps / "term41.app"
        executable = Path("Contents/MacOS/term41")
        if installed:
            marker = app / "Contents/Resources/term41-installed"
            marker.parent.mkdir(parents=True)
            marker.touch()
            (app / executable).parent.mkdir()
            (app / executable).write_text("old\n", encoding="ascii")

        tools = root / "bin"
        tools.mkdir()
        stub = tools / "uname"
        stub.write_text(TOOLS, encoding="ascii")
        stub.chmod(0o755)
        for tool in ("xcrun", "sips", "iconutil", "codesign", "mv", "lsregister"):
            (tools / tool).symlink_to(stub.name)
        binary = root / "new-term41"
        binary.write_text("new\n", encoding="ascii")
        binary.chmod(0o755)
        (root / "resources").symlink_to(INSTALLER.resolve().parents[1] / "resources")
        installer = root / "scripts/install_macos.sh"
        installer.parent.mkdir()
        # Redirect the fixed macOS tool path in the fixture copy only.
        source = INSTALLER.read_text(encoding="ascii")
        self.assertIn(REGISTER, source)
        installer.write_text(
            source.replace(REGISTER, str(tools / "lsregister")), encoding="ascii"
        )
        log = root / "register.log"
        result = subprocess.run(
            ["sh", str(installer), "--uninstall" if uninstall else str(binary)],
            env=dict(
                os.environ,
                HOME=str(home),
                PATH=os.pathsep.join((str(tools), os.defpath)),
                FAULT=fault,
                INSTALL_BINARY=str(binary),
                INSTALL_SCRIPT=str(installer),
                LOCK_ERROR=str(root / "lock.log"),
                REAL_MV=shutil.which("mv", path=os.defpath),
                REGISTER_LOG=str(log),
            ),
            capture_output=True,
            check=False,
            text=True,
            timeout=5,
        )
        self.assertFalse((apps / ".term41-install.lock").exists())
        stages = list(apps.glob(".term41.*"))
        registered = (
            log.read_text(encoding="ascii").splitlines() if log.exists() else []
        )
        return result, app / executable, stages, registered

    def test_successful_replacement_discards_backup(self):
        result, executable, stages, registered = self.install()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(executable.read_text(encoding="ascii"), "new\n")
        self.assertEqual(stages, [])
        self.assertEqual(registered, ["new"])

    def test_signing_does_not_allow_install_or_uninstall_to_overlap(self):
        result, executable, stages, registered = self.install("concurrent")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(executable.read_text(encoding="ascii"), "new\n")
        self.assertEqual(stages, [])
        self.assertEqual(registered, ["new"])

    def test_uninstall_releases_lock_after_removing_owned_app(self):
        result, executable, stages, registered = self.install(uninstall=True)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertFalse(executable.parents[2].exists())
        self.assertEqual(stages, [])
        self.assertEqual(registered, ["old"])

    def test_refuses_unmanaged_app_created_during_signing(self):
        result, executable, stages, registered = self.install(
            "unmanaged", installed=False
        )
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("Refusing to replace an unmanaged application", result.stderr)
        self.assertEqual(executable.read_text(encoding="ascii"), "unmanaged\n")
        self.assertFalse((executable.parents[2] / "term41.app").exists())
        self.assertEqual(stages, [])
        self.assertEqual(registered, [])

    def test_failed_or_interrupted_replacement_restores_previous_app(self):
        for fault, status, registrations in (
            ("verify", 1, []),
            ("backup", 1, []),
            ("backup-term", 143, ["old"]),
            ("publish", 1, ["old"]),
            ("publish-term", 143, ["old"]),
            ("register", 1, ["new", "old"]),
            ("register-term", 143, ["new", "old"]),
        ):
            with self.subTest(fault=fault):
                result, executable, stages, registered = self.install(fault)
                self.assertEqual(result.returncode, status, result.stderr)
                self.assertEqual(executable.read_text(encoding="ascii"), "old\n")
                self.assertEqual(stages, [])
                self.assertEqual(registered, registrations)

    def test_failed_fresh_install_removes_published_app(self):
        result, executable, stages, registered = self.install(
            "register", installed=False
        )
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertFalse(executable.parents[2].exists())
        self.assertEqual(stages, [])
        self.assertEqual(registered, ["new"])

    def test_failed_restore_leaves_backup_available(self):
        for fault, registrations in (("rollback", ["new"]), ("restore", [])):
            with self.subTest(fault=fault):
                result, executable, stages, registered = self.install(fault)
                self.assertEqual(result.returncode, 1, result.stderr)
                self.assertEqual(executable.exists(), fault == "rollback")
                self.assertEqual(len(stages), 1)
                backup = stages[0] / "previous.app/Contents/MacOS/term41"
                self.assertEqual(backup.read_text(encoding="ascii"), "old\n")
                self.assertIn(str(stages[0]), result.stderr)
                self.assertEqual(registered, registrations)
