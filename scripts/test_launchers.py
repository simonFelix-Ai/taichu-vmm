# SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
"""Verify launcher paths and explicit offline mode without starting a container."""

from pathlib import Path
import platform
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

    def test_failed_sdk_export_preserves_the_archive_and_sidecar(self):
        engine = self.executable("engine", """
case "$1" in
image) exit 0 ;;
save)
    if [ "$2" = -o ]; then printf payload > "$3"; else printf payload; fi
    exit "$FAIL_SAVE" ;;
*) exit 99 ;;
esac""")
        dist = self.root / "delivery files"
        dist.mkdir()
        extensions = ["tar", "tar.gz"] + (["tar.zst"] if shutil.which("zstd") else [])
        for ext in extensions:
            with self.subTest(ext=ext):
                path = dist / ("sdk image." + ext)
                checksum = dist / (path.name + ".sha256")
                command = [SCRIPTS / "docker-env.sh", "save", path]
                env = {"CONTAINER_ENGINE": str(engine), "TAICHU_OFFLINE": "1"}
                path.write_bytes(b"previous")
                checksum.write_text("previous digest")
                failed = subprocess.run(command, env={**env, "FAIL_SAVE": "71"},
                                        capture_output=True, timeout=10)
                self.assertNotEqual(failed.returncode, 0)
                self.assertEqual(path.read_bytes(), b"previous")
                self.assertEqual(checksum.read_text(), "previous digest")
                subprocess.run(command, env={**env, "FAIL_SAVE": "0"},
                               capture_output=True, check=True, timeout=10)
                subprocess.run(["sha256sum", "--check", "--quiet", checksum.name],
                               check=True, cwd=dist, timeout=10)
                self.assertFalse(any(p.name.startswith(".") for p in dist.iterdir()))

    def test_checksum_failure_does_not_replace_the_previous_delivery(self):
        binary = self.executable("studio", "exit 0")
        dist = self.root / "delivery files"
        dist.mkdir()
        program = dist / f"taichu-studio-linux-{platform.machine()}"
        program.write_bytes(b"previous executable")
        (dist / "existing.tar").write_bytes(b"prior package")
        manifest = dist / "SHA256SUMS.txt"
        manifest.write_text("previous manifest")
        self.executable("sha256sum", "echo partial; exit 75")
        env = {"TAICHU_STUDIO_BIN": str(binary), "OUT_DIR": str(dist), "TAICHU_OFFLINE": "1"}
        command = [SCRIPTS / "package_offline.sh", "studio-bundle"]
        result = subprocess.run(command, capture_output=True, timeout=10,
                                env={**env, "PATH": f"{self.root}:/usr/bin:/bin"})
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(manifest.read_text(), "previous manifest")
        self.assertEqual(program.read_bytes(), b"previous executable")
        subprocess.run(command, check=True, capture_output=True, env=env, timeout=10)
        self.assertEqual(program.read_bytes(), binary.read_bytes())
        self.assertEqual(len(manifest.read_text().splitlines()), 2)
        subprocess.run(["sha256sum", "--check", "--quiet", manifest.name], cwd=dist, check=True)
        self.assertFalse(any(p.name.startswith(".") for p in dist.iterdir()))

    def test_repeated_exports_refresh_both_kinds_of_checksums(self):
        dist = self.root / "combined delivery"
        studio = self.executable("studio", "exit 0")
        engine = self.executable("engine", """
case "$1" in
image) exit 0 ;;
save) printf '%s' "$PAYLOAD" > "$3" ;;
*) exit 99 ;;
esac""")
        sdk = dist / "taichu-sdk-local copy.tar"
        env = {"TAICHU_STUDIO_BIN": str(studio), "OUT_DIR": str(dist),
               "TAICHU_OFFLINE": "1", "CONTAINER_ENGINE": str(engine),
               "TAICHU_DELIVERY_RECEIPT": "1"}

        def publish(command, payload):
            result = subprocess.run(command, check=True, text=True, capture_output=True,
                                    env={**env, "PAYLOAD": payload}, timeout=10)
            return [line.split(" ", 2)[-1] for line in result.stdout.splitlines()
                    if line.startswith("[taichu-delivery] ")]

        save = [SCRIPTS / "docker-env.sh", "save", sdk]
        pack = [SCRIPTS / "package_offline.sh", "studio-bundle"]
        publish(save, "first")
        name = f"taichu-studio-linux-{platform.machine()}"
        sidecar = dist / (name + ".sha256")
        sidecar.write_text("old checksum")
        published = publish(pack, "")
        saved = publish(save, "second")
        self.assertEqual(sdk.read_text(), "second")
        for checksum in ("SHA256SUMS.txt", sdk.name + ".sha256", sidecar.name):
            subprocess.run(["sha256sum", "--check", "--quiet", checksum], cwd=dist, check=True)
        self.assertCountEqual(published, [name, "SHA256SUMS.txt"])
        self.assertCountEqual(saved, [sdk.name, "SHA256SUMS.txt"])
        self.assertEqual(len((dist / "SHA256SUMS.txt").read_text().splitlines()), 2)

    def test_all_stages_the_entire_delivery_before_publishing(self):
        source = self.root / "VMM"
        for directory in ("scripts/package", "scripts/qemu", "vmm", "vendor", ".cargo"):
            (source / directory).mkdir(parents=True)
        for script in ("package_offline.sh", "package/package_offline.sh", "qemu/run_qemu.sh"):
            shutil.copy(SCRIPTS / script, source / "scripts" / script)
        (source / ".cargo/config.toml").write_text('[build]\ntarget-dir = "out/cargo"\n')
        for name in ("LICENSE", "COMMERCIAL_LICENSE.md"):
            (source / name).write_text("test")
        release = source / "out/cargo/aarch64-unknown-none-softfloat/release"
        release.mkdir(parents=True)
        for name in ("taichu-kernel", "taichu.bin", "boot.h1cfg"):
            (release / name).write_text("test")
        sdk = source / "scripts/docker-env.sh"
        sdk.write_text("""#!/bin/sh
if [ "$1" = save ]; then printf partial > "$2"; exit 73; fi
if [ "$3" = tar ]; then exec tar -cf - vendor; fi
exit 0
""")
        sdk.chmod(0o755)
        dist = source / "out/dist"
        dist.mkdir()
        manifest = dist / "SHA256SUMS.txt"
        manifest.write_text("previous")
        result = subprocess.run([source / "scripts/package_offline.sh", "all"], cwd=source,
                                capture_output=True, timeout=10,
                                env={"TAICHU_VERSION": "test", "TAICHU_OFFLINE": "1"})
        self.assertEqual(result.returncode, 73, result.stderr)
        self.assertEqual(list(dist.iterdir()), [manifest])
        self.assertEqual(manifest.read_text(), "previous")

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
