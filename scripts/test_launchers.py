# SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
"""Verify launcher paths and explicit offline mode without starting a container."""

from pathlib import Path
import shutil
import subprocess
import tarfile
import tempfile
import unittest


SCRIPTS = Path(__file__).resolve().parent


class Launchers(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)

    def executable(self, name, body):
        file = self.root / name
        file.write_text("#!/bin/sh\n" + body + "\n")
        file.chmod(0o755)
        return file

    def test_relative_paths_survive_changing_into_the_vmm_tree(self):
        binary = self.executable("Studio CLI", 'printf "%s\\n" "$TAICHU_VMM_ROOT" "$@"')
        checkout = self.root / "VMM checkout"
        checkout.mkdir()
        output = subprocess.check_output(
            [SCRIPTS / "docker-env.sh", "cli", "validate", "-i", "test config.json"],
            cwd=self.root, text=True, timeout=10,
            env={"TAICHU_STUDIO_BIN": binary.name, "TAICHU_VMM_ROOT": checkout.name},
        )
        self.assertEqual(output.splitlines(), [str(checkout), "cli", "validate", "-i", "test config.json"])

    def test_explicit_offline_also_applies_to_guest_builders(self):
        engine = self.executable("engine", 'if [ "$1" = run ]; then printf "%s\\n" "$*"; fi')
        for command in ("exec", "prepare-guests", "build-guests", "build-rk3588-guests"):
            with self.subTest(command=command):
                args = ["true"] if command == "exec" else []
                output = subprocess.check_output(
                    [SCRIPTS / "docker-env.sh", command, *args], cwd=self.root,
                    env={"CONTAINER_ENGINE": str(engine), "TAICHU_OFFLINE": "1"},
                    timeout=10, text=True,
                )
                self.assertIn("--network none", output)
                self.assertIn("CARGO_NET_OFFLINE=true", output)
                self.assertIn("TAICHU_OFFLINE=1", output)

    def test_missing_images_do_not_start_an_implicit_build_when_offline(self):
        engine = self.executable("engine", 'echo "$1" >> calls; [ "$1" != image ]')
        result = subprocess.run(
            [SCRIPTS / "docker-env.sh", "qemu"], cwd=self.root, capture_output=True,
            env={"CONTAINER_ENGINE": str(engine), "TAICHU_OFFLINE": "1"}, timeout=10,
        )
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual((self.root / "calls").read_text().splitlines(), ["image"])

    def test_offline_kernel_build_in_an_existing_sdk(self):
        self.executable("cargo", 'echo "$CARGO_NET_OFFLINE"; exit 17')
        result = subprocess.run(
            [SCRIPTS / "build/build_kernel.sh"], capture_output=True, text=True, timeout=10,
            env={"PATH": f"{self.root}:/usr/bin:/bin", "OBJCOPY": "true",
                 "TAICHU_SDK_IN_CONTAINER": "1", "TAICHU_OFFLINE": "1", "CARGO_NET_OFFLINE": "false"},
        )
        self.assertEqual(result.returncode, 17, result.stderr)
        self.assertEqual(result.stdout.strip(), "true")

    def test_source_bundle_can_be_repacked_without_an_sdk_or_build_caches(self):
        source = self.root / "VMM checkout"
        (source / "scripts/package").mkdir(parents=True)
        for script in ("package_offline.sh", "package/package_offline.sh"):
            shutil.copy(SCRIPTS / script, source / "scripts" / script)
        (source / ".cargo").mkdir()
        (source / ".cargo/config.toml").write_text('[build]\ntarget-dir = "out/cargo"\n')
        (source / "vmm").mkdir()
        (source / "vmm/main.rs").write_text("fn main() {}\n")
        for path in ("scripts/board/__pycache__/stats.pyc", "docs/tmp.pyc", "vmm/target/log",
                     "scripts/.env", "scripts/run.log", "docs/node_modules/lib/index.js"):
            file = source / path
            file.parent.mkdir(parents=True, exist_ok=True)
            file.write_text("generated")
        (self.root / "vendor/sample").mkdir(parents=True)
        (self.root / "vendor/sample/lib.rs").write_text("// vendored\n")
        sdk = source / "scripts/docker-env.sh"
        sdk.write_text('#!/bin/sh\nexec tar -C "$SDK" -cf - vendor\n')
        sdk.chmod(0o755)
        env = {"TAICHU_OFFLINE": "1", "SDK": str(self.root)}
        for generation in ("first", "second"):
            result = subprocess.run(
                [source / "scripts/package_offline.sh", "source-bundle"], cwd=source,
                env={**env, "TAICHU_VERSION": generation}, capture_output=True, text=True, timeout=10,
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            name = "taichu-src-offline-" + generation
            archive = source / "out/dist" / (name + ".tar.gz")
            with tarfile.open(archive) as package:
                self.assertFalse(any(p.endswith((".pyc", ".env", ".log", "/target/log"))
                                     or "/node_modules/" in p for p in package.getnames()))
            subprocess.run(["tar", "-xzf", archive, "-C", self.root], check=True)
            source = self.root / name
            config = (source / ".cargo/config.toml").read_text()
            self.assertEqual(config.count("[source.crates-io]"), 1)
            self.assertEqual(config.count("[net]"), 1)
            self.assertIn('target-dir = "out/cargo"', config)
            self.assertTrue((source / "vmm/main.rs").is_file())
            self.assertEqual((source / "vendor/sample/lib.rs").read_text(), "// vendored\n")
            # An existing bundle supplies its own locked vendor tree.
            (source / "scripts/docker-env.sh").write_text("#!/bin/sh\nexit 17\n")

    def test_offline_docker_bundle_exports_only_a_local_image(self):
        engine = self.executable("engine", """
echo "$1" >> "$CALLS"
case "$1" in
image) exit "$MISSING" ;;
save) echo "local SDK" ;;
*) exit 9 ;;
esac""")
        calls = self.root / "calls"
        for missing in (0, 1):
            with self.subTest(missing=missing):
                calls.write_text("")
                result = subprocess.run(
                    [SCRIPTS / "package_offline.sh", "docker-bundle"],
                    env={"CONTAINER_ENGINE": str(engine), "TAICHU_OFFLINE": "1",
                         "OUT_DIR": str(self.root / "dist"), "TAICHU_VERSION": "test",
                         "MISSING": str(missing), "CALLS": str(calls)},
                    cwd=self.root, capture_output=True, timeout=10, text=True,
                )
                expected = ["image"] if missing else ["image", "save"]
                self.assertEqual(calls.read_text().splitlines(), expected)
                self.assertEqual(result.returncode == 0, not missing, result.stderr)

    def test_offline_builders_do_not_fetch_missing_inputs_inside_an_sdk(self):
        root = self.root / "checkout"
        build = root / "scripts/build"
        build.mkdir(parents=True)
        for tool in ("aarch64-linux-gnu-gcc", "aarch64-linux-gnu-ld", "aarch64-linux-gnu-objcopy",
                     "make", "flex", "bison", "bc", "dtc", "cpio", "gzip", "tar", "xz", "bzip2", "file"):
            self.executable(tool, "exit 9")
        for tool in ("curl", "git", "docker"):
            self.executable(tool, 'echo "$0 $*" >> "$CALLS"; exit 9')
        calls = self.root / "calls"
        for name in ("prepare_dual_os_images", "build_dual_os_from_source", "build_threadx_guest",
                     "build_rk3588_qualification", "build_rk3588_workloads"):
            with self.subTest(name=name):
                if name == "build_rk3588_qualification":
                    (build / "prepare_dual_os_images.sh").write_text("#!/bin/sh\nexit 0\n")
                script = build / (name + ".sh")
                shutil.copy(SCRIPTS / "build" / script.name, script)
                calls.write_text("")
                result = subprocess.run(
                    ["bash", script], cwd=root, capture_output=True, text=True, timeout=10,
                    env={"PATH": f"{self.root}:/usr/bin:/bin", "CALLS": str(calls),
                         "TAICHU_SDK_IN_CONTAINER": "1", "TAICHU_OFFLINE": "1"},
                )
                self.assertNotEqual(result.returncode, 0)
                self.assertEqual(calls.read_text(), "")
                self.assertIn("offline", result.stderr.lower())

    def test_cached_workload_requires_a_local_builder_and_isolated_run(self):
        build = self.root / "scripts/build"
        build.mkdir(parents=True)
        script = build / "build_rk3588_workloads.sh"
        shutil.copy(SCRIPTS / "build" / script.name, script)
        self.executable("sha256sum", "cat >/dev/null")  # Simulate a cached model.
        self.executable("curl", "exit 9")
        self.executable("docker", 'echo "$*" >> calls; if [ "$1" = image ]; then exit "$MISSING"; fi')
        calls = self.root / "calls"
        for missing in (0, 1):
            with self.subTest(missing=missing):
                calls.write_text("")
                result = subprocess.run(
                    ["bash", script], cwd=self.root, capture_output=True, text=True, timeout=10,
                    env={"PATH": f"{self.root}:/usr/bin:/bin", "TAICHU_OFFLINE": "1",
                         "MISSING": str(missing)},
                )
                commands = calls.read_text().splitlines()
                self.assertEqual([c.split()[0] for c in commands],
                                 ["image"] if missing else ["image", "run"])
                self.assertEqual(result.returncode == 0, not missing, result.stderr)
                if not missing:
                    for flag in ("--network none", "TAICHU_OFFLINE=1", "--pull=never"):
                        self.assertIn(flag, commands[1])


if __name__ == "__main__":
    unittest.main()
